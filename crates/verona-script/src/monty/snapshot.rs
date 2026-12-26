//! Authenticate worker-produced state and protect the host key (#210, #755).

use std::{fmt, sync::Arc};

use secrecy::{ExposeSecret, SecretBox};
use verona_types::secret::REDACTED;

use super::{MONTY_VERSION, MontyRuntime, Paused, Result, RuntimeError, Snapshot, State};

const RUNTIME: &str = "monty";

/// Host-owned key for authenticating Monty snapshots.
///
/// Clones share one allocation, zeroed when the last handle drops. The key
/// has no public reader. Supply the same key to restore after a restart.
#[derive(Clone)]
pub struct SnapshotKey(Arc<SecretBox<[u8; blake3::KEY_LEN]>>);

impl SnapshotKey {
    /// Take ownership of a private random key dedicated to snapshots.
    #[must_use]
    pub fn new(bytes: Box<[u8; blake3::KEY_LEN]>) -> Self {
        Self(Arc::new(SecretBox::new(bytes)))
    }

    fn hasher(&self) -> blake3::Hasher {
        blake3::Hasher::new_keyed(self.0.expose_secret())
    }
}

impl fmt::Debug for SnapshotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

#[test]
fn cloned_snapshot_keys_share_one_allocation_until_the_last_drop() {
    let key = SnapshotKey::new(Box::new([7; blake3::KEY_LEN]));
    let clone = key.clone();
    let storage = Arc::downgrade(&key.0);
    assert!(Arc::ptr_eq(&key.0, &clone.0));
    drop(key);
    assert_eq!(storage.strong_count(), 1);
    drop(clone);
    assert!(storage.upgrade().is_none());
}

fn version() -> String {
    format!("{MONTY_VERSION}+verona.1")
}

fn mac(runtime: &MontyRuntime, payload: &[u8]) -> blake3::Hash {
    let mut hasher = runtime.key.hasher();
    if let Some(stubs) = &runtime.stubs {
        // Separate typed snapshots from untyped ones, keeping the
        // existing wire format for hosts without a tool registry.
        hasher
            .update(b"typed-tools-v1")
            .update(stubs.fingerprint().as_digest().as_bytes());
    }
    hasher
        .update(RUNTIME.as_bytes())
        .update(version().as_bytes())
        .update(payload)
        .finalize()
}

// Keep the native dump binary. The fixed footer locates the JSON sidecar
// (limits, outstanding calls and any results already supplied by the host).
pub(super) fn seal(paused: &Paused) -> Result<Snapshot> {
    let mut bytes = paused.dump.clone();
    #[expect(
        clippy::map_err_ignore,
        reason = "the state is text, numbers and JSON, so it always serializes"
    )]
    serde_json::to_writer(&mut bytes, &paused.state).map_err(|_| RuntimeError::InvalidSnapshot)?;
    #[expect(clippy::map_err_ignore, reason = "a length always fits in 64 bits")]
    let length = u64::try_from(paused.dump.len()).map_err(|_| RuntimeError::InvalidSnapshot)?;
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(mac(&paused.runtime, &bytes).as_bytes());
    Ok(Snapshot {
        runtime: RUNTIME.into(),
        version: version(),
        bytes,
    })
}

pub(super) fn open(runtime: &MontyRuntime, snapshot: &Snapshot) -> Result<Paused> {
    if snapshot.runtime != RUNTIME || snapshot.version != version() {
        return Err(RuntimeError::IncompatibleSnapshot);
    }
    let (payload, tag) = snapshot
        .bytes
        .split_last_chunk::<{ blake3::OUT_LEN }>()
        .ok_or(RuntimeError::InvalidSnapshot)?;
    if mac(runtime, payload) != blake3::Hash::from_bytes(*tag) {
        return Err(RuntimeError::InvalidSnapshot);
    }
    let (body, footer) = payload
        .split_last_chunk::<8>()
        .ok_or(RuntimeError::InvalidSnapshot)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "a length that does not fit is past the end of the snapshot"
    )]
    let length =
        usize::try_from(u64::from_le_bytes(*footer)).map_err(|_| RuntimeError::InvalidSnapshot)?;
    let (dump, metadata) = body
        .split_at_checked(length)
        .ok_or(RuntimeError::InvalidSnapshot)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote the script's calls and their results"
    )]
    let state: State =
        serde_json::from_slice(metadata).map_err(|_| RuntimeError::InvalidSnapshot)?;
    if state.pending.is_empty() || dump.is_empty() {
        return Err(RuntimeError::InvalidSnapshot);
    }
    Ok(Paused {
        runtime: runtime.clone(),
        state,
        dump: dump.to_vec(),
    })
}
