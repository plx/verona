//! Identity types for the session data model. Owned by #72.
//!
//! Every identity in the spec's vocabulary table (section 2) has its own
//! newtype, so one kind of id cannot be passed where another is expected:
//!
//! ```compile_fail,E0308
//! use verona_model::id::{AttemptId, IdGen, ScopeId, SequentialIdGen};
//!
//! fn close_scope(_scope: ScopeId) {}
//!
//! let ids = SequentialIdGen::new();
//! let attempt: AttemptId = ids.next_id();
//! close_scope(attempt); // error: expected `ScopeId`, found `AttemptId`
//! ```
//!
//! The same code compiles when the call gets a fresh id, which is inferred
//! to be a `ScopeId`, so the example above fails only at the call:
//!
//! ```
//! use verona_model::id::{AttemptId, IdGen, ScopeId, SequentialIdGen};
//!
//! fn close_scope(_scope: ScopeId) {}
//!
//! let ids = SequentialIdGen::new();
//! let attempt: AttemptId = ids.next_id();
//! close_scope(ids.next_id());
//! ```
//!
//! # Generated ids
//!
//! Generated ids wrap a UUID version 7: 48 bits of Unix milliseconds followed
//! by counter and random bits. They are globally unique, and ids made later
//! sort after ids made earlier. Ordering is a convenience for display and
//! storage locality only; the spec orders history by [`Seq`], never by id.
//!
//! The text form is a type prefix, an underscore, and the 32 lowercase hex
//! digits of the UUID, for example
//! `ses_00000000000070008000000000000000`. Parsing checks the prefix, so a
//! scope id string does not parse as an attempt id. Serde uses the same text
//! form.
//!
//! | Type | Prefix |
//! | --- | --- |
//! | [`SessionId`] | `ses` |
//! | [`EventId`] | `evt` |
//! | [`EpochId`] | `epo` |
//! | [`EntryId`] | `ent` |
//! | [`RevisionId`] | `rev` |
//! | [`CheckpointId`] | `chk` |
//! | [`ScopeId`] | `scp` |
//! | [`AttemptId`] | `att` |
//! | [`ProposalId`] | `prp` |
//! | [`SignalId`] | `sig` |
//! | [`OutcomeId`] | `out` |
//! | [`ProjectionId`] | `prj` |
//! | [`InvocationId`] | `inv` |
//! | [`OperationId`] | `opn` |
//! | [`MessageId`] | `msg` |
//! | [`NoteId`] | `nte` |
//! | [`GrantId`] | `grt` |
//! | [`CommandId`] | `cmd` |
//! | [`ProtocolGroupId`] | `pgr` |
//! | [`WorkspaceRefId`] | `wsr` |
//! | [`ExportId`] | `exp` |
//!
//! [`GENERATED_ID_PREFIXES`] lists these prefixes.
//!
//! Ids come from an [`IdGen`]. [`SystemIdGen`] reads the clock;
//! [`SequentialIdGen`] is deterministic, for tests and replay fixtures.
//!
//! # Other identities
//!
//! - [`PolicyId`] names a policy and its version, such as
//!   `pol_review.default@3`. Policies are code or prompt text outside the
//!   data model, so their ids are chosen names, not generated values.
//! - [`ProjectId`] names a project (spec 3.7). It is a name such as
//!   `verona-` and 16 hex digits, and a recorded one can be any text.
//! - [`ObjectRef`] is the BLAKE3 digest of an immutable content object,
//!   written `blake3:` followed by 64 lowercase hex digits. It wraps the
//!   shared [`Blake3Digest`].
//! - [`Seq`] is the session sequence number assigned at local commit.

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;
use verona_types::{ApprovalId, Blake3Digest};

// The id of a project (spec 2). It is defined in `verona_types` so that
// `verona-config`, which makes the ids, can reach it, and re-exported here so
// that spec-facing code names it at this path.
#[doc(inline)]
pub use verona_types::ProjectId;

/// Why a string did not parse as an id, policy id, or object reference.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseIdError {
    /// The string does not start with the expected prefix and separator.
    #[error("expected a `{expected}` id, found {found:?}")]
    WrongPrefix {
        /// The prefix and separator the type requires, such as `ses_`.
        expected: &'static str,
        /// The string that was given.
        found: String,
    },
    /// The prefix is right but the rest is not in canonical form.
    #[error("malformed `{prefix}` id {found:?}: {reason}")]
    Malformed {
        /// The prefix and separator of the type being parsed.
        prefix: &'static str,
        /// The string that was given.
        found: String,
        /// What is wrong with the string.
        reason: &'static str,
    },
}

/// A generated identity: a UUID version 7 with a type prefix.
///
/// Every generated id type in this module implements this trait. It lets
/// generic code, such as [`IdGen::next_id`], build any id from a UUID.
///
/// Only this module implements it. The trait is sealed, so another crate
/// cannot implement it and have [`IdGen::next_id`] make ids of a type that
/// the data model does not define. The supertrait that seals it cannot be
/// named outside this crate:
///
/// ```compile_fail,E0603
/// use verona_model::id::sealed::Sealed; // error: module `sealed` is private
/// ```
///
/// The same line naming `Id` itself compiles:
///
/// ```
/// use verona_model::id::Id;
/// ```
pub trait Id:
    sealed::Sealed
    + Copy
    + Eq
    + Ord
    + std::hash::Hash
    + fmt::Debug
    + fmt::Display
    + FromStr<Err = ParseIdError>
{
    /// The type prefix used in the text form, without the underscore.
    const PREFIX: &'static str;

    /// Wraps a UUID. The UUID is not checked; ids from an [`IdGen`] are
    /// version 7.
    fn from_uuid(uuid: Uuid) -> Self;

    /// The UUID underneath.
    fn as_uuid(&self) -> Uuid;
}

/// Seals [`Id`].
mod sealed {
    /// A supertrait of [`Id`](super::Id) that only the ids of this module
    /// implement, so that no other crate can implement `Id`.
    #[expect(unnameable_types, reason = "sealed: only define_id! implements Id")]
    pub trait Sealed {}
}

/// Returns true if `s` is exactly `len` lowercase hex digits.
fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Parses `s` as `<prefix>_<32 lowercase hex digits>`.
fn parse_prefixed_uuid(s: &str, prefix_sep: &'static str) -> Result<Uuid, ParseIdError> {
    let Some(hex) = s.strip_prefix(prefix_sep) else {
        return Err(ParseIdError::WrongPrefix {
            expected: prefix_sep,
            found: s.to_owned(),
        });
    };
    let malformed = |reason| ParseIdError::Malformed {
        prefix: prefix_sep,
        found: s.to_owned(),
        reason,
    };
    if !is_lower_hex(hex, 32) {
        return Err(malformed("expected 32 lowercase hex digits"));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "32 hex digits are always a UUID, so there is no cause to keep"
    )]
    Uuid::try_parse(hex).map_err(|_| malformed("not a UUID"))
}

/// Defines every generated id newtype, each with its prefix, text form,
/// and serde.
///
/// It is called once, with every generated id. That call also emits
/// [`GENERATED_ID_PREFIXES`], and under `cfg(test)` a function that
/// round-trips each type, so the list and the tests cover every id this
/// module defines. A second call would emit them twice and fail to compile.
/// The `@one` rule defines one type and is not called directly.
macro_rules! define_id {
    ($($(#[$meta:meta])* $name:ident, $prefix:literal;)+) => {
        $(define_id!(@one $(#[$meta])* $name, $prefix);)+

        /// The prefix of every generated id type, in the order the types are
        /// defined.
        ///
        /// The text form of every generated id is one of these prefixes, an
        /// underscore, and 32 lowercase hex digits. The list is generated
        /// from the same definitions as the types, so it names every
        /// generated id. [`PolicyId`] is not in it, because its text form is
        /// a name and a version, not a UUID.
        ///
        /// ```
        /// use verona_model::id::{GENERATED_ID_PREFIXES, NoteId, SessionId};
        ///
        /// assert!(GENERATED_ID_PREFIXES.contains(&SessionId::PREFIX));
        /// assert!(GENERATED_ID_PREFIXES.contains(&NoteId::PREFIX));
        /// ```
        pub const GENERATED_ID_PREFIXES: &[&str] = &[$(<$name as Id>::PREFIX),+];

        /// Round-trips an id of every generated type, made by `ids`, and
        /// returns their text forms in the order the types are defined.
        #[cfg(test)]
        fn round_trip_every_id_type(ids: &impl IdGen) -> Vec<String> {
            vec![$({
                let id = ids.next_id::<$name>();
                tests::round_trip(id);
                id.to_string()
            }),+]
        }
    };
    (@one $(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        ///
        #[doc = concat!("The text form is `", $prefix, "_` followed by 32 lowercase hex digits.")]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Uuid);

        impl $name {
            #[doc = concat!("The type prefix, `", $prefix, "`.")]
            pub const PREFIX: &'static str = $prefix;

            /// Wraps a UUID. The UUID is not checked; ids from an [`IdGen`]
            /// are version 7.
            #[must_use]
            #[expect(
                clippy::same_name_method,
                reason = "a const fn twin of the Id method, which a trait method cannot be"
            )]
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// The UUID underneath.
            #[must_use]
            #[expect(
                clippy::same_name_method,
                reason = "a const fn twin of the Id method, which a trait method cannot be"
            )]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl sealed::Sealed for $name {}

        impl Id for $name {
            const PREFIX: &'static str = $prefix;

            fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "_{}"), self.0.simple())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        impl FromStr for $name {
            type Err = ParseIdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_prefixed_uuid(s, concat!($prefix, "_")).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = String::deserialize(deserializer)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

define_id! {
    /// One ordinary agent loop and its durable history.
    SessionId, "ses";

    /// A recorded observation or committed harness action. Its order within
    /// a session comes from its [`Seq`], not from this id.
    EventId, "evt";

    /// A period with a fixed preamble and one entry tree.
    EpochId, "epo";

    /// One occurrence of content or structure in a context.
    EntryId, "ent";

    /// One selected path through the entry tree.
    RevisionId, "rev";

    /// A named, legal cut in a context.
    CheckpointId, "chk";

    /// One immutable goal, optionally with an outcome contract. Globally
    /// unique.
    ScopeId, "scp";

    /// One execution of a scope under a particular parent attempt.
    AttemptId, "att";

    /// A requested lifecycle change and the decision on it.
    ProposalId, "prp";

    /// A report from an attempt that something beyond its own goal needs to
    /// change.
    SignalId, "sig";

    /// A primary result, its projections, optional exports and notes, and
    /// source references.
    OutcomeId, "out";

    /// One rendering of an outcome at a given level of detail.
    ProjectionId, "prj";

    /// One model inference using a frozen input.
    InvocationId, "inv";

    /// A tool call, script, background job, or other execution.
    OperationId, "opn";

    /// A user, client, or cross-session communication.
    MessageId, "msg";

    /// A note recorded during work or at closure (spec 9.1, 9.5). Added by
    /// #353.
    NoteId, "nte";

    /// A permission grant, scoped to the session or to one attempt (spec
    /// 12.1). Added by #353.
    GrantId, "grt";

    /// A command a client submitted. The event envelope carries it so a
    /// command sent twice is applied once (spec 3.2). Added by #353.
    CommandId, "cmd";

    /// A group of entries the provider protocol requires to stay together,
    /// such as a tool call and its result (spec 4.1, 4.4). Added by #353.
    ProtocolGroupId, "pgr";

    /// A recorded reference to workspace state (spec 8.7). Added by #353.
    WorkspaceRefId, "wsr";

    /// A durable artifact or defined runtime capability that an outcome
    /// exports (spec 9.5). Added by #353.
    ExportId, "exp";
}

/// The id of the approval request that asks whether an operation may run: the
/// operation id's text.
///
/// The engine uses it to ask, the sandbox to match an answer to its operation,
/// and ACP to show an approval and its tool call as one. Only this conversion
/// and [`OperationId::scope_change_approval`] make an approval id from an
/// operation.
///
/// ```
/// use verona_model::id::{IdGen, OperationId, SequentialIdGen};
/// use verona_types::ApprovalId;
///
/// let operation: OperationId = SequentialIdGen::new().next_id();
/// assert_eq!(ApprovalId::from(operation).as_str(), operation.to_string());
/// ```
impl From<OperationId> for ApprovalId {
    fn from(operation: OperationId) -> Self {
        Self::new(operation.to_string())
    }
}

/// What follows the operation id's text in the id that
/// [`OperationId::scope_change_approval`] makes.
const SCOPE_CHANGE: &str = "/scope-change";

impl OperationId {
    /// The id of the approval request about the change that a scope tool's
    /// call proposes.
    ///
    /// The engine can ask about one such call twice: whether the tool may run,
    /// and then whether to make the change. The second question has this id and
    /// the first the id that `ApprovalId::from` makes. A late answer to the
    /// first question then names no open question, so it cannot settle the
    /// second, which the person may not have seen (#1460).
    ///
    /// ```
    /// use verona_model::id::{IdGen, OperationId, SequentialIdGen};
    /// use verona_types::ApprovalId;
    ///
    /// let operation: OperationId = SequentialIdGen::new().next_id();
    /// let change = operation.scope_change_approval();
    /// assert_ne!(change, ApprovalId::from(operation));
    /// assert_eq!(OperationId::of_approval(&change), Some(operation));
    /// ```
    #[must_use]
    pub fn scope_change_approval(self) -> ApprovalId {
        ApprovalId::new(format!("{self}{SCOPE_CHANGE}"))
    }

    /// The operation that an approval request is about, or `None` for an id
    /// that was not made from an operation.
    #[must_use]
    pub fn of_approval(approval: &ApprovalId) -> Option<Self> {
        let id = approval.as_str();
        // An approval id can be any string, so other text is no error.
        id.strip_suffix(SCOPE_CHANGE).unwrap_or(id).parse().ok()
    }
}

/// A source of fresh ids.
///
/// Engine code takes an `IdGen` instead of reading the clock, so tests and
/// replay fixtures can supply [`SequentialIdGen`] and get the same ids on
/// every run.
pub trait IdGen {
    /// Returns a UUID that this generator has not returned before.
    fn next_uuid(&self) -> Uuid;

    /// Returns a fresh id of any generated id type.
    fn next_id<I: Id>(&self) -> I
    where
        Self: Sized,
    {
        I::from_uuid(self.next_uuid())
    }
}

impl<G: IdGen + ?Sized> IdGen for &G {
    fn next_uuid(&self) -> Uuid {
        (**self).next_uuid()
    }
}

/// Generates UUID version 7 ids from the system clock.
///
/// Within one process the ids increase strictly, even when several are made
/// in the same millisecond.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemIdGen;

impl IdGen for SystemIdGen {
    fn next_uuid(&self) -> Uuid {
        Uuid::now_v7()
    }
}

/// Generates the same UUID version 7 ids on every run, for tests.
///
/// The `n`th id (counting from zero) has the timestamp `start_millis + n` and
/// carries `n` in its counter bits, so ids increase strictly and are easy to
/// predict.
///
/// ```
/// use verona_model::id::{IdGen, SequentialIdGen, SessionId};
///
/// let first: SessionId = SequentialIdGen::new().next_id();
/// let again: SessionId = SequentialIdGen::new().next_id();
/// assert_eq!(first, again);
/// ```
#[derive(Debug)]
pub struct SequentialIdGen {
    start_millis: u64,
    next: AtomicU64,
}

impl SequentialIdGen {
    /// The default start time: the Unix epoch, so generated ids are plainly
    /// test values.
    pub const DEFAULT_START_MILLIS: u64 = 0;

    /// A generator starting at [`Self::DEFAULT_START_MILLIS`].
    #[must_use]
    pub const fn new() -> Self {
        Self::starting_at(Self::DEFAULT_START_MILLIS)
    }

    /// A generator whose first id has the timestamp `start_millis`.
    #[must_use]
    pub const fn starting_at(start_millis: u64) -> Self {
        Self {
            start_millis,
            next: AtomicU64::new(0),
        }
    }
}

impl Default for SequentialIdGen {
    fn default() -> Self {
        Self::new()
    }
}

impl IdGen for SequentialIdGen {
    fn next_uuid(&self) -> Uuid {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let mut counter = [0u8; 10];
        counter[2..].copy_from_slice(&n.to_be_bytes());
        uuid::Builder::from_unix_timestamp_millis(self.start_millis.wrapping_add(n), &counter)
            .into_uuid()
    }
}

/// A policy and its version.
///
/// A policy is code or prompt text outside the data model that makes a
/// decision the data model records. The spec requires its id to include a
/// version, so a recorded decision names exactly the policy that made it.
///
/// The name is one or more of `a-z`, `0-9`, `.`, `-`, and `_`. The text
/// form is `pol_<name>@<version>`:
///
/// ```
/// use verona_model::id::PolicyId;
///
/// let id = PolicyId::new("review.default", 3).unwrap();
/// assert_eq!(id.to_string(), "pol_review.default@3");
/// assert_eq!("pol_review.default@3".parse::<PolicyId>().unwrap(), id);
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PolicyId {
    name: String,
    version: u32,
}

impl PolicyId {
    /// The type prefix, `pol`.
    pub const PREFIX: &'static str = "pol";

    const PREFIX_SEP: &'static str = "pol_";

    /// Builds a policy id from a name and version.
    ///
    /// # Errors
    ///
    /// Returns [`ParseIdError::Malformed`] if the name is empty or has a
    /// character other than `a-z`, `0-9`, `.`, `-`, and `_`.
    pub fn new(name: impl Into<String>, version: u32) -> Result<Self, ParseIdError> {
        let name = name.into();
        if !Self::valid_name(&name) {
            return Err(ParseIdError::Malformed {
                prefix: Self::PREFIX_SEP,
                found: name,
                reason: "policy name must be one or more of a-z, 0-9, '.', '-', '_'",
            });
        }
        Ok(Self { name, version })
    }

    /// The policy's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The policy's version.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    fn valid_name(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_'))
    }
}

impl fmt::Display for PolicyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}@{}", Self::PREFIX_SEP, self.name, self.version)
    }
}

impl fmt::Debug for PolicyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for PolicyId {
    type Err = ParseIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some(rest) = s.strip_prefix(Self::PREFIX_SEP) else {
            return Err(ParseIdError::WrongPrefix {
                expected: Self::PREFIX_SEP,
                found: s.to_owned(),
            });
        };
        let malformed = |reason| ParseIdError::Malformed {
            prefix: Self::PREFIX_SEP,
            found: s.to_owned(),
            reason,
        };
        let (name, version) = rest
            .split_once('@')
            .ok_or_else(|| malformed("expected `<name>@<version>`"))?;
        if !Self::valid_name(name) {
            return Err(malformed(
                "policy name must be one or more of a-z, 0-9, '.', '-', '_'",
            ));
        }
        // Canonical decimal only: no sign, no leading zeros.
        let canonical = !version.is_empty()
            && version.bytes().all(|b| b.is_ascii_digit())
            && (version == "0" || !version.starts_with('0'));
        if !canonical {
            return Err(malformed(
                "version must be a decimal number without leading zeros",
            ));
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the text is a decimal number here, so the parser's error can only say that it is too large, as the reason does"
        )]
        let version = version
            .parse()
            .map_err(|_| malformed("version does not fit in 32 bits"))?;
        Ok(Self {
            name: name.to_owned(),
            version,
        })
    }
}

impl Serialize for PolicyId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PolicyId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A reference to an immutable content object: the BLAKE3 digest of its
/// bytes.
///
/// The text form is `blake3:` followed by 64 lowercase hex digits, the
/// prefixed form of the [`Blake3Digest`] it wraps. Naming the algorithm
/// keeps stored references readable if another digest is ever added.
/// [`as_digest`](Self::as_digest) and the `From` impls convert between the
/// two, so code that reads the object store passes the digest on unchanged.
///
/// ```
/// use verona_model::id::ObjectRef;
/// use verona_types::Blake3Digest;
///
/// let r = ObjectRef::of(b"hello");
/// assert!(r.to_string().starts_with("blake3:"));
/// assert_eq!(r.to_string().parse::<ObjectRef>().unwrap(), r);
/// assert_eq!(r.as_digest(), &Blake3Digest::of(b"hello"));
/// assert_eq!(ObjectRef::from(Blake3Digest::of(b"hello")), r);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectRef(Blake3Digest);

impl ObjectRef {
    /// The prefix of the text form, without the colon.
    pub const PREFIX: &'static str = "blake3";

    /// The prefix of the text form, with the colon.
    const PREFIX_SEP: &'static str = Blake3Digest::PREFIX;

    /// The reference for an object with these bytes.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(Blake3Digest::of(bytes))
    }

    /// Wraps digest bytes computed elsewhere, such as by a streaming
    /// [`blake3::Hasher`].
    #[must_use]
    pub const fn from_digest(digest: [u8; 32]) -> Self {
        Self(Blake3Digest::from_bytes(digest))
    }

    /// The digest, which is also the object's address in the store.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }
}

impl From<blake3::Hash> for ObjectRef {
    fn from(hash: blake3::Hash) -> Self {
        Self(hash.into())
    }
}

impl From<Blake3Digest> for ObjectRef {
    fn from(digest: Blake3Digest) -> Self {
        Self(digest)
    }
}

impl From<ObjectRef> for Blake3Digest {
    fn from(reference: ObjectRef) -> Self {
        reference.0
    }
}

impl fmt::Display for ObjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::PREFIX_SEP, self.0)
    }
}

impl fmt::Debug for ObjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for ObjectRef {
    type Err = ParseIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some(hex) = s.strip_prefix(Self::PREFIX_SEP) else {
            return Err(ParseIdError::WrongPrefix {
                expected: Self::PREFIX_SEP,
                found: s.to_owned(),
            });
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "the digest's error repeats only the text and the form expected, and Malformed has both"
        )]
        Blake3Digest::from_hex(hex)
            .map(Self)
            .map_err(|_| ParseIdError::Malformed {
                prefix: Self::PREFIX_SEP,
                found: s.to_owned(),
                reason: "expected 64 lowercase hex digits",
            })
    }
}

impl Serialize for ObjectRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ObjectRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// The session sequence number: the order in which events were committed
/// locally.
///
/// The spec orders a session's history by `Seq`, not by time or id. The
/// journal assigns it at commit; `(session id, seq)` is unique. It displays
/// and serializes as a plain number.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Seq(u64);

impl Seq {
    /// The lowest sequence number.
    pub const ZERO: Self = Self(0);

    /// Wraps a raw sequence number.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The raw sequence number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The next sequence number, or `None` at `u64::MAX`.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for Seq {
    type Err = std::num::ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self)
    }
}

impl From<Seq> for u64 {
    fn from(seq: Seq) -> Self {
        seq.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use proptest::prelude::*;

    use super::*;

    /// Round-trips one generated id type through text and JSON. The
    /// `define_id!` call uses it in `round_trip_every_id_type`.
    pub(super) fn round_trip<I>(id: I)
    where
        I: Id + Serialize + for<'de> Deserialize<'de>,
    {
        let text = id.to_string();
        assert!(text.starts_with(&format!("{}_", I::PREFIX)), "{text}");
        assert_eq!(text.len(), I::PREFIX.len() + 1 + 32);
        assert_eq!(text.parse::<I>().unwrap(), id);

        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{text}\""));
        assert_eq!(serde_json::from_str::<I>(&json).unwrap(), id);
    }

    #[test]
    fn every_id_type_round_trips() {
        round_trip_every_id_type(&SequentialIdGen::new());
        round_trip_every_id_type(&SystemIdGen);
    }

    #[test]
    fn prefix_list_has_one_entry_per_id_type() {
        let texts = round_trip_every_id_type(&SequentialIdGen::new());
        assert_eq!(texts.len(), GENERATED_ID_PREFIXES.len());
        for (text, prefix) in texts.iter().zip(GENERATED_ID_PREFIXES) {
            assert!(text.starts_with(&format!("{prefix}_")), "{text} {prefix}");
        }
    }

    #[test]
    fn prefixes_are_distinct() {
        let mut seen = HashSet::new();
        for prefix in GENERATED_ID_PREFIXES {
            assert!(seen.insert(*prefix), "duplicate prefix {prefix}");
        }
        assert!(seen.insert(PolicyId::PREFIX));
    }

    #[test]
    fn one_id_type_does_not_parse_as_another() {
        let scope: ScopeId = SequentialIdGen::new().next_id();
        let err = scope.to_string().parse::<AttemptId>().unwrap_err();
        assert!(matches!(
            err,
            ParseIdError::WrongPrefix {
                expected: "att_",
                ..
            }
        ));
        assert!(
            serde_json::from_str::<AttemptId>(&serde_json::to_string(&scope).unwrap()).is_err()
        );
    }

    #[test]
    fn each_question_about_an_operation_has_its_own_id_and_names_the_operation() {
        let operation: OperationId = SequentialIdGen::new().next_id();
        let permission = ApprovalId::from(operation);
        let change = operation.scope_change_approval();
        assert_ne!(permission, change);
        for question in [permission, change] {
            assert_eq!(OperationId::of_approval(&question), Some(operation));
        }
        for other in [
            String::new(),
            "toolu_01".into(),
            SCOPE_CHANGE.into(),
            format!("{operation}{SCOPE_CHANGE}{SCOPE_CHANGE}"),
            format!("{operation}/other"),
        ] {
            assert_eq!(OperationId::of_approval(&other.as_str().into()), None);
        }
    }

    #[test]
    fn rejects_non_canonical_ids() {
        for bad in [
            "ses_",
            "ses_019b0a1c2d3e7f40800000000000000",
            "ses_019b0a1c2d3e7f4080000000000000011",
            "ses_019B0A1C2D3E7F408000000000000001",
            "ses_019b0a1c-2d3e-7f40-8000-000000000001",
            "ses_019b0a1c2d3e7f40800000000000000g",
            "SES_019b0a1c2d3e7f408000000000000001",
            "ses-019b0a1c2d3e7f408000000000000001",
            "019b0a1c2d3e7f408000000000000001",
        ] {
            assert!(bad.parse::<SessionId>().is_err(), "{bad} parsed");
        }
        assert!(
            "ses_019b0a1c2d3e7f408000000000000001"
                .parse::<SessionId>()
                .is_ok()
        );
    }

    #[test]
    fn sequential_generator_is_deterministic() {
        let a = SequentialIdGen::new();
        let b = SequentialIdGen::new();
        let from_a: Vec<Uuid> = (0..100).map(|_| a.next_uuid()).collect();
        let from_b: Vec<Uuid> = (0..100).map(|_| b.next_uuid()).collect();
        assert_eq!(from_a, from_b);

        let first: SessionId = SequentialIdGen::new().next_id();
        assert_eq!(first.to_string(), "ses_00000000000070008000000000000000");
    }

    #[test]
    fn sequential_generator_makes_increasing_v7_ids() {
        let ids = SequentialIdGen::new();
        let uuids: Vec<Uuid> = (0..1000).map(|_| ids.next_uuid()).collect();
        for pair in uuids.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        for uuid in &uuids {
            assert_eq!(uuid.get_version_num(), 7);
        }
        let text: Vec<String> = uuids
            .iter()
            .map(|u| EventId::from_uuid(*u).to_string())
            .collect();
        assert!(text.is_sorted(), "text form sorts like the ids");
    }

    #[test]
    fn system_generator_makes_increasing_v7_ids() {
        let uuids: Vec<Uuid> = (0..1000).map(|_| SystemIdGen.next_uuid()).collect();
        for pair in uuids.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        assert!(uuids.iter().all(|u| u.get_version_num() == 7));
    }

    #[test]
    fn id_gen_is_dyn_compatible() {
        let ids: &dyn IdGen = &SequentialIdGen::new();
        let _ = ids.next_uuid();
    }

    #[test]
    fn policy_id_round_trips() {
        let id = PolicyId::new("signal_resolution.v2-beta", 0).unwrap();
        assert_eq!(id.name(), "signal_resolution.v2-beta");
        assert_eq!(id.version(), 0);
        assert_eq!(id.to_string(), "pol_signal_resolution.v2-beta@0");
        assert_eq!(id.to_string().parse::<PolicyId>().unwrap(), id);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, "\"pol_signal_resolution.v2-beta@0\"");
        assert_eq!(serde_json::from_str::<PolicyId>(&json).unwrap(), id);
    }

    #[test]
    fn policy_id_rejects_bad_input() {
        assert!(PolicyId::new("", 1).is_err());
        assert!(PolicyId::new("Review", 1).is_err());
        assert!(PolicyId::new("a@b", 1).is_err());
        for bad in [
            "review@1",
            "pol_review",
            "pol_@1",
            "pol_review@",
            "pol_review@01",
            "pol_review@+1",
            "pol_review@-1",
            "pol_review@4294967296",
            "pol_re view@1",
            "pol_a@b@1",
        ] {
            assert!(bad.parse::<PolicyId>().is_err(), "{bad} parsed");
        }
    }

    #[test]
    fn object_ref_matches_blake3() {
        let r = ObjectRef::of(b"");
        assert_eq!(
            r.to_string(),
            "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(ObjectRef::from(blake3::hash(b"")), r);
        assert_eq!(ObjectRef::from_digest(*r.as_digest().as_bytes()), r);
    }

    #[test]
    fn object_ref_converts_to_and_from_its_digest() {
        let digest = Blake3Digest::of(b"");
        let r = ObjectRef::from(digest);
        assert_eq!(r, ObjectRef::of(b""));
        assert_eq!(r.as_digest(), &digest);
        assert_eq!(Blake3Digest::from(r), digest);
        assert_eq!(r.to_string(), digest.to_prefixed());
        assert_eq!(serde_json::to_value(r).unwrap(), digest.to_prefixed());
        assert_eq!(r.to_string().parse::<ObjectRef>(), Ok(r));
        assert_eq!(Blake3Digest::parse_prefixed(&r.to_string()), Ok(digest));
    }

    #[test]
    fn object_ref_rejects_bad_input() {
        let hex = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
        assert!(format!("blake3:{hex}").parse::<ObjectRef>().is_ok());
        for bad in [
            hex.to_owned(),
            format!("sha256:{hex}"),
            format!("blake3:{}", hex.to_uppercase()),
            format!("blake3:{}", &hex[1..]),
            format!("blake3:{hex}0"),
        ] {
            assert!(bad.parse::<ObjectRef>().is_err(), "{bad} parsed");
        }
        assert_eq!(
            hex.parse::<ObjectRef>(),
            Err(ParseIdError::WrongPrefix {
                expected: "blake3:",
                found: hex.to_owned(),
            })
        );
        let short = format!("blake3:{}", &hex[1..]);
        assert_eq!(
            short.parse::<ObjectRef>(),
            Err(ParseIdError::Malformed {
                prefix: "blake3:",
                found: short.clone(),
                reason: "expected 64 lowercase hex digits",
            })
        );
    }

    #[test]
    fn seq_behaves_like_a_counter() {
        assert_eq!(Seq::ZERO.next(), Some(Seq::new(1)));
        assert_eq!(Seq::new(u64::MAX).next(), None);
        assert_eq!(Seq::new(42).to_string(), "42");
        assert_eq!("42".parse::<Seq>().unwrap(), Seq::new(42));
        assert_eq!(serde_json::to_string(&Seq::new(42)).unwrap(), "42");
        assert_eq!(serde_json::from_str::<Seq>("42").unwrap(), Seq::new(42));
        assert_eq!(u64::from(Seq::new(7)), 7);
    }

    proptest! {
        #[test]
        fn any_uuid_round_trips(bits: u128) {
            round_trip(SessionId::from_uuid(Uuid::from_u128(bits)));
            round_trip(MessageId::from_uuid(Uuid::from_u128(bits)));
        }

        #[test]
        fn any_digest_round_trips(digest: [u8; 32]) {
            let r = ObjectRef::from_digest(digest);
            prop_assert_eq!(r.to_string().parse::<ObjectRef>().unwrap(), r);
            let json = serde_json::to_string(&r).unwrap();
            prop_assert_eq!(serde_json::from_str::<ObjectRef>(&json).unwrap(), r);
        }

        #[test]
        fn any_policy_id_round_trips(name in "[a-z0-9._-]{1,24}", version: u32) {
            let id = PolicyId::new(name, version).unwrap();
            prop_assert_eq!(id.to_string().parse::<PolicyId>().unwrap(), id);
        }

        #[test]
        fn later_uuid_sorts_later_in_text(a: u128, b: u128) {
            let (ia, ib) = (EventId::from_uuid(Uuid::from_u128(a)), EventId::from_uuid(Uuid::from_u128(b)));
            prop_assert_eq!(ia.cmp(&ib), ia.to_string().cmp(&ib.to_string()));
        }
    }
}
