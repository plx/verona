//! Versioned portable session bundles (#265). Each JSON record occupies one
//! line: a header, the original journal events, one record per reachable
//! immutable object, then a trailer. Object bytes are base64 encoded. Project
//! indexes and live writer state are rebuilt at the destination.

mod edges;
#[cfg(test)]
mod tests;

use crate::{
    journal::{Journal, JournalError},
    layout::ProjectStore,
    objects::{FsObjectStore, MediaType, Object, ObjectError, ObjectStore},
    projections::{ProjectionError, Projector},
    sessions::SessionError,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use edges::Edges;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use verona_model::{
    apply::{AnyEvent, ApplyError},
    event::{DecodeError, EventKind, JournalEvent, RawEvent},
    id::{EventId, ObjectRef, Seq, SessionId},
    state::SessionState,
};
use verona_types::Blake3Digest;

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum Record {
    Header {
        version: u32,
        session: SessionId,
        head: Seq,
    },
    Event {
        event: Box<RawEvent>,
    },
    Object {
        reference: ObjectRef,
        media_type: MediaType,
        data: String,
    },
    End {
        /// A hash of the records before it, not the address of an object,
        /// written `blake3:<hex>`.
        #[serde(with = "verona_types::digest::prefixed")]
        content_digest: Blake3Digest,
        objects: u64,
    },
}

/// An export or import failed before the destination session was published.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BundleError {
    /// The stream or private staging directory could not be read or written.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A JSON record was malformed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// The data-model version cannot decode a known event.
    #[error(transparent)]
    Decode(#[from] DecodeError),
    /// A journal prefix failed replay.
    #[error(transparent)]
    Apply(#[from] ApplyError),
    /// The object's bytes or metadata could not be verified.
    #[error(transparent)]
    Object(#[from] ObjectError),
    /// The journal could not be read.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The destination could not apply the journal and its projections.
    #[error(transparent)]
    Projection(#[from] ProjectionError),
    /// The session does not exist or a writer is active.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// The bundle's framing, digest or closed set of objects is invalid.
    #[error("invalid session bundle: {0}")]
    Invalid(String),
    /// The embedded journal format has no object schema in this build.
    #[error("cannot determine object dependencies for event {kind} at schema version {version}")]
    OpaqueEvent {
        /// Unrecognized or newer event kind.
        kind: String,
        /// Recorded event schema version.
        version: u32,
    },
    /// The destination already has a different history for this identity.
    #[error("session {0} already has a different journal")]
    Conflict(SessionId),
}

/// Writes the ordered event bytes to the trailer digest, including a delimiter.
fn hash_event(hash: &mut blake3::Hasher, event: &RawEvent) -> Result<(), BundleError> {
    serde_json::to_writer(&mut *hash, event)?;
    hash.update(b"\n");
    Ok(())
}

// Object references authenticate the bytes. Include their media types in the
// trailer as well, so a damaged type cannot silently change their interpretation.
fn hash_object(
    hash: &mut blake3::Hasher,
    reference: ObjectRef,
    ty: &MediaType,
) -> Result<(), BundleError> {
    serde_json::to_writer(&mut *hash, &(reference, ty))?;
    hash.update(b"\n");
    Ok(())
}

#[derive(Default)]
struct Prefix {
    ids: BTreeSet<EventId>,
    state: SessionState,
    edges: Edges,
}

impl Prefix {
    fn observe(&mut self, session: SessionId, row: &RawEvent) -> Result<(), BundleError> {
        if row.session_id != session
            || row.seq.get() != self.ids.len() as u64 + 1
            || (self.ids.is_empty() && row.kind != EventKind::SessionCreated)
            || row
                .caused_by
                .iter()
                .any(|cause| cause.session_id == session && !self.ids.contains(&cause.event_id))
            || !self.ids.insert(row.id)
        {
            return Err(BundleError::Invalid(
                "invalid journal identity, sequence, first event or local cause".into(),
            ));
        }
        let decoded = AnyEvent::from_raw(row.clone())?;
        let JournalEvent::Known(event) = &decoded else {
            return Err(BundleError::OpaqueEvent {
                kind: row.kind.to_string(),
                version: row.schema_version,
            });
        };
        self.state.apply(&decoded)?;
        self.edges.event(event);
        Ok(())
    }
}

fn write_record(out: &mut impl Write, record: &Record) -> Result<(), BundleError> {
    serde_json::to_writer(&mut *out, record)?;
    out.write_all(b"\n")?;
    Ok(())
}

impl Edges {
    fn walk(
        &mut self,
        objects: &dyn ObjectStore,
        mut visit: impl FnMut(ObjectRef, Object) -> Result<(), BundleError>,
    ) -> Result<BTreeSet<ObjectRef>, BundleError> {
        // The same bytes can occur in two typed positions with different edges.
        let mut traversed = BTreeSet::new();
        let mut emitted = BTreeSet::new();
        if let Some(unknown) = &self.unknown_reference {
            return Err(BundleError::Invalid(format!(
                "unsupported reference type {unknown}"
            )));
        }
        while let Some((reference, kind)) = self.pending.pop_first() {
            if !traversed.insert((reference, kind)) {
                continue;
            }
            let object = objects.get(reference.as_digest())?;
            self.nested(kind, &object)?;
            if emitted.insert(reference) {
                visit(reference, object)?;
            }
        }
        Ok(emitted)
    }
}

impl ProjectStore {
    /// Exports a consistent journal frontier and its referenced immutable
    /// objects. Linked sessions retain their identities and can be exported
    /// separately. Use a temporary output file when publishing a bundle.
    ///
    /// # Errors
    ///
    /// Returns an error for a missing session or object, unsupported event
    /// version, corruption, or an output failure. A failed export has no
    /// complete trailer.
    pub fn export_session(
        &self,
        session: SessionId,
        mut output: impl Write,
    ) -> Result<(), BundleError> {
        let events = self.read_events(&session, Seq::ZERO)?;
        let head = events.last().ok_or(SessionError::NotFound(session))?.seq;
        write_record(
            &mut output,
            &Record::Header {
                version: VERSION,
                session,
                head,
            },
        )?;
        let mut hash = blake3::Hasher::new();
        let mut prefix = Prefix::default();
        for event in events {
            prefix.observe(session, &event)?;
            hash_event(&mut hash, &event)?;
            write_record(
                &mut output,
                &Record::Event {
                    event: Box::new(event),
                },
            )?;
        }
        let refs = prefix
            .edges
            .walk(self.objects().as_ref(), |reference, object| {
                hash_object(&mut hash, reference, &object.meta.media_type)?;
                write_record(
                    &mut output,
                    &Record::Object {
                        reference,
                        media_type: object.meta.media_type,
                        data: STANDARD.encode(object.bytes),
                    },
                )
            })?;
        write_record(
            &mut output,
            &Record::End {
                content_digest: hash.finalize().into(),
                objects: refs.len() as u64,
            },
        )?;
        output.flush()?;
        Ok(())
    }

    /// Restores one bundle under its recorded session ID. The journal,
    /// object digests and references are verified in private staging first.
    /// Reimporting the same history is idempotent. A different destination
    /// history is preserved. The imported journal keeps its recorded project.
    ///
    /// # Errors
    ///
    /// Fails for an invalid or incomplete bundle, an active writer, a
    /// conflicting journal or incompatible stored media type, or storage I/O.
    pub fn import_session(&self, input: impl Read) -> Result<SessionState, BundleError> {
        let mut records = serde_json::Deserializer::from_reader(input).into_iter::<Record>();
        let Some(Record::Header {
            version: VERSION,
            session,
            head,
        }) = records.next().transpose()?
        else {
            return Err(BundleError::Invalid("missing or unsupported header".into()));
        };
        let dir = tempfile::tempdir()?;
        let staged = FsObjectStore::open(dir.path().join("objects"))?;
        let events = read_bundle(&mut records, &staged, session, head)?;
        let _lease = self.try_session_writer(session)?;
        let previous = self.read_events(&session, Seq::ZERO)?;
        if !previous.is_empty() && previous != events.rows {
            return Err(BundleError::Conflict(session));
        }
        for reference in events.objects {
            let obj = staged.get(reference.as_digest())?;
            let put = self.objects().put(&obj.meta.media_type, &obj.bytes)?;
            if put.meta.media_type != obj.meta.media_type {
                return Err(BundleError::Invalid(format!(
                    "destination media type differs for {reference}"
                )));
            }
            if !put.created {
                self.objects().get(&put.meta.digest)?;
            }
        }
        if previous.is_empty() {
            Projector::new().append_events(self, &session, Seq::ZERO, &events.rows)?;
        }
        Ok(self.load_session(session)?)
    }
}

struct Imported {
    rows: Vec<RawEvent>,
    objects: BTreeSet<ObjectRef>,
}

fn read_bundle(
    records: &mut impl Iterator<Item = Result<Record, serde_json::Error>>,
    staged: &FsObjectStore,
    session: SessionId,
    head: Seq,
) -> Result<Imported, BundleError> {
    let mut rows = Vec::new();
    let mut hash = blake3::Hasher::new();
    let mut prefix = Prefix::default();
    let mut objects = BTreeSet::new();
    let mut closed = false;
    for record in records {
        match record? {
            Record::Event { event } if !closed && objects.is_empty() => {
                prefix.observe(session, &event)?;
                hash_event(&mut hash, &event)?;
                rows.push(*event);
            }
            Record::Object {
                reference,
                media_type,
                data,
            } if !closed => {
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|e| BundleError::Invalid(e.to_string()))?;
                if !objects.insert(reference) || ObjectRef::of(&bytes) != reference {
                    return Err(BundleError::Invalid(format!(
                        "duplicate or corrupt object {reference}"
                    )));
                }
                hash_object(&mut hash, reference, &media_type)?;
                staged.put(&media_type, &bytes)?;
            }
            Record::End {
                content_digest,
                objects: count,
            } if !closed => {
                if rows.is_empty()
                    || rows.last().map(|r| r.seq) != Some(head)
                    || Blake3Digest::from(hash.finalize()) != content_digest
                    || objects.len() as u64 != count
                {
                    return Err(BundleError::Invalid(
                        "journal frontier, digest or object count does not match".into(),
                    ));
                }
                closed = true;
            }
            _ => {
                return Err(BundleError::Invalid(
                    "misordered or additional record".into(),
                ));
            }
        }
    }
    if !closed {
        return Err(BundleError::Invalid("missing trailer".into()));
    }
    if prefix.edges.walk(staged, |_, _| Ok(()))? != objects {
        return Err(BundleError::Invalid(
            "bundle contains unreferenced objects".into(),
        ));
    }
    Ok(Imported { rows, objects })
}
