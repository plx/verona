//! Authenticate worker-produced state before Monty sees it (#210).

use super::{MONTY_VERSION, MontyRuntime, Paused, Result, RuntimeError, Snapshot, State};

const RUNTIME: &str = "monty";

fn version() -> String {
    format!("{MONTY_VERSION}+verona.1")
}

fn mac(runtime: &MontyRuntime, payload: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new_keyed(&runtime.key);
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
    serde_json::to_writer(&mut bytes, &paused.state).map_err(|_| RuntimeError::InvalidSnapshot)?;
    bytes.extend_from_slice(
        &u64::try_from(paused.dump.len())
            .map_err(|_| RuntimeError::InvalidSnapshot)?
            .to_le_bytes(),
    );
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
    let length =
        usize::try_from(u64::from_le_bytes(*footer)).map_err(|_| RuntimeError::InvalidSnapshot)?;
    let (dump, metadata) = body
        .split_at_checked(length)
        .ok_or(RuntimeError::InvalidSnapshot)?;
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
