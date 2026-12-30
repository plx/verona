//! Bounded retrieval of indexed text by its original receipt (#272).

use super::{ArchiveHit, ArchiveRecordKind, SearchError, snapshot};
use crate::{
    journal::{Journal, Seq},
    layout::ProjectStore,
    projections::{Projector, open_read_only},
    schema::StoreOptions,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use verona_model::{
    id::{ProjectId, SessionId},
    refs::EventRef,
};

/// Identifies a specific searchable record. Several records may share an event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveHandle {
    /// The recording event, including the originating session.
    pub event: EventRef,
    /// The indexed record family, such as `note` or `outcome`.
    pub kind: ArchiveRecordKind,
    /// The stable ID within that family.
    pub record_id: String,
}

impl ArchiveHit {
    /// The handle for loading this hit independently of ordering or its excerpt.
    #[must_use]
    pub fn handle(&self) -> ArchiveHandle {
        ArchiveHandle {
            event: self.event,
            kind: self.kind,
            record_id: self.record_id.clone(),
        }
    }
}

/// Up to 8 KiB of the visible text indexed for a directly recorded item.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ArchivePage {
    /// A complete UTF-8 slice.
    pub text: String,
    /// Byte offset to pass to the next load. Omitted at the end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
}

impl ProjectStore {
    /// Loads a page from a record in the host-authorized project and session.
    /// The zero-based offset must lie on a UTF-8 boundary. Unknown handles or
    /// different assignments produce `None`. Only indexed visible text is read.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive cannot be synchronized, a source object
    /// is missing, or the offset is invalid.
    pub fn archive_page(
        &self,
        project: &ProjectId,
        session: SessionId,
        handle: &ArchiveHandle,
        offset: u64,
    ) -> Result<Option<ArchivePage>, SearchError> {
        let key = session.to_string();
        if handle.event.session_id != session || self.head(&session)? == Seq::ZERO {
            return Ok(None);
        }
        let start = offset
            .checked_add(1)
            .and_then(|n| i64::try_from(n).ok())
            .ok_or(SearchError::InvalidOffset)?;
        let conn = open_read_only(&self.session_path(&session), &StoreOptions::default())?;
        let tx = snapshot(&conn, self, &Projector::new(), session)?;
        // BLOB offsets preserve embedded NUL and bound the bytes crossing into Rust.
        let row = tx
            .query_row(
                "SELECT length(CAST(f.body AS BLOB)), substr(CAST(f.body AS BLOB),?6,8192),
                    EXISTS(SELECT 1 FROM archive_pending WHERE session=r.session AND seq=r.seq)
             FROM archive_records r JOIN archive_text f ON f.rowid=r.rowid
             JOIN projection_sessions s ON s.session_id=r.session
             WHERE r.session=?1 AND s.project_id=?2 AND r.event=?3 AND r.kind=?4 AND r.id=?5",
                params![
                    key,
                    project.as_str(),
                    handle.event.event_id.to_string(),
                    handle.kind.as_str(),
                    handle.record_id,
                    start
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default(),
                        r.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((length, bytes, incomplete)) = row else {
            return Ok(None);
        };
        if incomplete {
            return Err(SearchError::Incomplete);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the conversion error says only that the number does not fit, which SQLite's error says with the number"
        )]
        let length = u64::try_from(length)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, length))?;
        decode_page(offset, length, bytes).map(Some)
    }
}

fn decode_page(offset: u64, length: u64, mut bytes: Vec<u8>) -> Result<ArchivePage, SearchError> {
    if offset > length {
        return Err(SearchError::InvalidOffset);
    }
    if let Err(error) = std::str::from_utf8(&bytes) {
        // Only the trailing scalar may be split by our page limit.
        if error.error_len().is_some() || error.valid_up_to() == 0 {
            return Err(SearchError::InvalidOffset);
        }
        bytes.truncate(error.valid_up_to());
    }
    let end = offset + bytes.len() as u64;
    #[expect(
        clippy::map_err_ignore,
        reason = "the bytes are UTF-8 here: the check above cut a scalar that the page limit split"
    )]
    Ok(ArchivePage {
        text: String::from_utf8(bytes).map_err(|_| SearchError::InvalidOffset)?,
        next_offset: (end < length).then_some(end),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn unicode_pages_reassemble_the_original(
            body in proptest::collection::vec(any::<char>(), 1..160)
                  .prop_map(|chars| chars.into_iter().collect::<String>()),
            window in 4usize..40,
        ) {
            let mut offset = 0;
            let mut rebuilt = String::new();
            loop {
                let end = body.len().min(offset + window);
                let page = decode_page(offset as u64, body.len() as u64, body.as_bytes()[offset..end].to_vec()).unwrap();
                rebuilt.push_str(&page.text);
                let Some(next) = page.next_offset else { break };
                prop_assert!(next > offset as u64);
                offset = usize::try_from(next).unwrap();
            }
            prop_assert_eq!(rebuilt, body);
        }
    }
}
