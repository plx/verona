//! Session lifecycle records (spec 3.8). Owned by #368.
//!
//! The events that describe the session itself are few, and the
//! per-project catalog (spec 3.7) is built from them. Each record here is
//! the payload of one `session.*` event. The reducer derives the session's
//! project, working directory, title, and status from them
//! ([`crate::state::SessionInfo`]).
//!
//! - A session's first event is `session.created`. Its project assignment
//!   and its starting configuration follow as ordinary events. A later
//!   `session.project_assigned` corrects an earlier one.
//! - A session is active from `session.created` or `session.resumed`, and
//!   sealed from `session.sealed`. No event follows `session.sealed` in its
//!   journal.
//! - Each side of a link records its own event: a predecessor records
//!   `session.sealed` with `continued_as`, and the successor records
//!   `session.continued_from`. No link needs a transaction across two
//!   journals.
//!
//! Child sessions record each side of their creation link independently (#283).
//!
//! [`RecordedWorkingDirectory`] is owned by #770.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use verona_types::AbsolutePath;

use crate::id::{AttemptId, ObjectRef, ProjectId, SessionId};
use crate::refs::{EventRef, SourceRef};

/// The payload of `session.created` (spec 3.8).
///
/// The envelope's `session_id` is the identity. The payload carries nothing
/// else: no configuration and no ambient state (spec 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionCreated {}

/// A parent reserved a new child session (spec 3.8 and 14.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildStarted {
    /// The new session's globally unique ID.
    pub child_session_id: SessionId,
    /// A detached attempt assigned to this child, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<AttemptId>,
}

/// The second event in a child session, identifying its creation cause (spec 3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildOf {
    /// The session whose writer reserved the child.
    pub parent_session_id: SessionId,
    /// The parent's execution context when it requested the child, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt_id: Option<AttemptId>,
    /// The parent's committed `session.child_started` event.
    pub cause: EventRef,
}

/// The payload of `session.project_assigned` (spec 3.7, 3.8).
///
/// A later assignment corrects an earlier one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProjectAssigned {
    /// The project ID. Names the data directory (spec 3.7).
    pub project_id: ProjectId,
    /// How the project was found.
    pub basis: ProjectBasis,
    /// The absolute path the session works in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<RecordedWorkingDirectory>,
    /// What the inference read, such as the origin URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceRef>,
}

/// The working directory that a `session.project_assigned` event holds
/// (spec 3.8).
///
/// A new one is made from an [`AbsolutePath`]. A recorded one is read as it
/// is, whatever its text, and is written back unchanged. If the text were
/// checked, one relative path that a host once recorded would keep the whole
/// session from being replayed. A path from another operating system need not
/// be absolute here either.
///
/// ```
/// use std::path::PathBuf;
/// use verona_model::session::RecordedWorkingDirectory;
/// use verona_types::AbsolutePath;
///
/// let path = AbsolutePath::try_from(PathBuf::from("/work/verona"))?;
/// let new = RecordedWorkingDirectory::try_from(path.clone())?;
/// assert_eq!(new.path(), Some(path));
///
/// let old: RecordedWorkingDirectory = serde_json::from_str(r#""work/verona""#)?;
/// assert_eq!(old.path(), None);
/// assert_eq!(old.as_str(), "work/verona");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RecordedWorkingDirectory(String);

impl RecordedWorkingDirectory {
    /// The directory, or `None` if the recorded text is not an absolute path
    /// on this system. Code that uses the directory takes it from here.
    #[must_use]
    pub fn path(&self) -> Option<AbsolutePath> {
        // The failure says only that the text is not an absolute path.
        AbsolutePath::try_from(PathBuf::from(&self.0)).ok()
    }

    /// The text as it was recorded, to show or to index.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A working directory that a session cannot record, because JSON holds only
/// UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("working directory must be UTF-8")]
pub struct WorkingDirectoryNotUtf8;

impl TryFrom<AbsolutePath> for RecordedWorkingDirectory {
    type Error = WorkingDirectoryNotUtf8;

    fn try_from(path: AbsolutePath) -> Result<Self, Self::Error> {
        path.as_path()
            .to_str()
            .map(|text| Self(text.to_owned()))
            .ok_or(WorkingDirectoryNotUtf8)
    }
}

/// How a session's project was found (spec 3.7, 3.8).
///
/// Inference tries the repository's normalized origin URL, then the
/// repository root, then the working directory. A declared project overrides
/// inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectBasis {
    /// The repository's normalized origin URL.
    OriginUrl,
    /// The repository's root path.
    RepositoryRoot,
    /// The working directory.
    WorkingDirectory,
    /// Declared explicitly.
    Declared,
}

/// The payload of `session.renamed` (spec 3.8).
///
/// The envelope's actor says who chose the title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRenamed {
    /// The new title.
    pub title: String,
}

/// The payload of `session.resumed` (spec 3.8).
///
/// Ambient inputs that changed while the session was idle follow as their
/// own events (spec 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionResumed {}

/// The payload of `session.sealed` (spec 3.8). No event follows it in the
/// session's journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSealed {
    /// Why the session was sealed.
    pub reason: SealReason,
    /// The successor, for a handoff to a new session (spec 10.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued_as: Option<SessionId>,
}

/// Why a session was sealed (spec 3.8). An open set: a reason this version
/// does not know is kept as written.
///
/// ```
/// use verona_model::session::SealReason;
///
/// let reason: SealReason = serde_json::from_str(r#""handed_off""#).unwrap();
/// assert_eq!(reason, SealReason::HandedOff);
/// let other: SealReason = serde_json::from_str(r#""migrated""#).unwrap();
/// assert_eq!(other.as_str(), "migrated");
/// assert_eq!(serde_json::to_string(&other).unwrap(), r#""migrated""#);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum SealReason {
    /// Handed off to a successor session (spec 10.4).
    HandedOff,
    /// The work ended.
    Ended,
    /// The session was archived.
    Archived,
    /// A reason this version does not know, kept as written.
    Other(String),
}

impl SealReason {
    /// The reason as written in the journal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::HandedOff => "handed_off",
            Self::Ended => "ended",
            Self::Archived => "archived",
            Self::Other(reason) => reason,
        }
    }
}

impl From<String> for SealReason {
    fn from(reason: String) -> Self {
        match reason.as_str() {
            "handed_off" => Self::HandedOff,
            "ended" => Self::Ended,
            "archived" => Self::Archived,
            _ => Self::Other(reason),
        }
    }
}

impl From<SealReason> for String {
    fn from(reason: SealReason) -> Self {
        match reason {
            SealReason::Other(reason) => reason,
            known => known.as_str().to_owned(),
        }
    }
}

impl fmt::Display for SealReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The payload of `session.continued_from`, recorded in the successor
/// (spec 3.8, 10.4).
///
/// The handoff to a new session is deferred (spec 18.2). The shape is fixed
/// now so that the catalog does not have to change when it arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContinuedFrom {
    /// The session this one continues.
    pub predecessor_session_id: SessionId,
    /// The predecessor's last event the successor takes into account.
    pub frontier: EventRef,
    /// The handoff, as an immutable object.
    pub handoff_ref: ObjectRef,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::id::{EventId, IdGen, SequentialIdGen};
    use crate::testing::round_trip;

    #[test]
    fn empty_payloads_are_empty_objects() {
        assert_eq!(round_trip(&SessionCreated {}), json!({}));
        assert_eq!(round_trip(&SessionResumed {}), json!({}));
    }

    #[test]
    fn project_assignment_round_trips() {
        let full = SessionProjectAssigned {
            project_id: "github.com/plx/verona".into(),
            basis: ProjectBasis::OriginUrl,
            working_directory: Some(RecordedWorkingDirectory("/work/verona".to_owned())),
            source: Some(SourceRef::External {
                locator: "git remote get-url origin".to_owned(),
                digest: None,
            }),
        };
        let json = round_trip(&full);
        assert_eq!(json["basis"], "origin_url");
        assert_eq!(json["working_directory"], "/work/verona");

        let bare = SessionProjectAssigned {
            project_id: "/work/scratch".into(),
            basis: ProjectBasis::WorkingDirectory,
            working_directory: None,
            source: None,
        };
        assert_eq!(
            round_trip(&bare),
            json!({ "project_id": "/work/scratch", "basis": "working_directory" })
        );

        for (basis, name) in [
            (ProjectBasis::OriginUrl, "origin_url"),
            (ProjectBasis::RepositoryRoot, "repository_root"),
            (ProjectBasis::WorkingDirectory, "working_directory"),
            (ProjectBasis::Declared, "declared"),
        ] {
            assert_eq!(round_trip(&basis), json!(name));
        }
    }

    #[test]
    fn a_recorded_project_id_keeps_its_bytes_whatever_its_text() {
        for text in [
            "verona-691889fcb8e66f2b",
            "github.com/plx/verona",
            "/work/scratch",
            r#"Café \"1\""#,
            "",
        ] {
            let bytes = format!(r#"{{"project_id":"{text}","basis":"declared"}}"#);
            let assigned: SessionProjectAssigned = serde_json::from_str(&bytes).unwrap();
            assert_eq!(serde_json::to_string(&assigned).unwrap(), bytes);
        }
    }

    #[test]
    fn a_recorded_working_directory_keeps_its_bytes_and_is_a_path_only_if_absolute() {
        for (text, absolute) in [
            ("/work/verona", true),
            ("/work/./verona/../verona/", true),
            ("work/verona", false),
            ("~/verona", false),
            ("C:\\\\work", false),
            ("", false),
        ] {
            let bytes =
                format!(r#"{{"project_id":"p","basis":"declared","working_directory":"{text}"}}"#);
            let assigned: SessionProjectAssigned = serde_json::from_str(&bytes).unwrap();
            assert_eq!(serde_json::to_string(&assigned).unwrap(), bytes);
            let path = assigned.working_directory.unwrap().path();
            let path = path.map(AbsolutePath::into_path_buf);
            // `Path` equality would miss a changed spelling.
            assert_eq!(
                path.map(PathBuf::into_os_string),
                absolute.then(|| text.into()),
                "{text}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_working_directory_keeps_its_spelling_and_is_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let path = |bytes: &[u8]| {
            let path = PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()));
            AbsolutePath::try_from(path).unwrap()
        };
        let recorded = RecordedWorkingDirectory::try_from(path(b"/work/../verona")).unwrap();
        assert_eq!(recorded.as_str(), "/work/../verona");
        assert_eq!(
            RecordedWorkingDirectory::try_from(path(b"/work/\xff")),
            Err(WorkingDirectoryNotUtf8)
        );
    }

    #[test]
    fn renamed_round_trips() {
        assert_eq!(
            round_trip(&SessionRenamed {
                title: "Fix the build".to_owned()
            }),
            json!({ "title": "Fix the build" })
        );
    }

    #[test]
    fn sealed_round_trips_with_known_and_unknown_reasons() {
        let ids = SequentialIdGen::new();
        let successor: SessionId = ids.next_id();
        let handed_off = SessionSealed {
            reason: SealReason::HandedOff,
            continued_as: Some(successor),
        };
        assert_eq!(
            round_trip(&handed_off),
            json!({ "reason": "handed_off", "continued_as": successor.to_string() })
        );
        for (reason, name) in [
            (SealReason::Ended, "ended"),
            (SealReason::Archived, "archived"),
            (SealReason::Other("migrated".to_owned()), "migrated"),
        ] {
            let sealed = SessionSealed {
                reason,
                continued_as: None,
            };
            assert_eq!(round_trip(&sealed), json!({ "reason": name }));
        }
        // A known reason never reads as `Other`.
        assert_eq!(SealReason::from("ended".to_owned()), SealReason::Ended);
    }

    #[test]
    fn continued_from_round_trips() {
        let ids = SequentialIdGen::new();
        let predecessor: SessionId = ids.next_id();
        let frontier = EventRef {
            session_id: predecessor,
            event_id: ids.next_id::<EventId>(),
        };
        let continued = SessionContinuedFrom {
            predecessor_session_id: predecessor,
            frontier,
            handoff_ref: ObjectRef::of(b"handoff"),
        };
        let json = round_trip(&continued);
        assert_eq!(json["predecessor_session_id"], predecessor.to_string());
        assert_eq!(json["frontier"]["event_id"], frontier.event_id.to_string());
    }
}
