//! Shared vocabulary types and the clock. No I/O except reading the wall
//! clock.
//!
//! Part of the Verona coding-agent harness. This crate sits at the bottom of
//! the workspace: it depends on nothing in the workspace and uses only the
//! dependencies that `crates/verona-core/tests/workspace_layout.rs` allows,
//! so every crate may depend on it. Shared vocabulary that the data-model
//! spec does not name belongs here; the ids the spec names stay in
//! `verona_model::id`, except [`ProjectId`], which that module re-exports.
//! See `AGENTS.md` at the repository root.
//!
//! Each module's doc comment says what the module owns and any rules of
//! its own, and the Types table in the root `GLOSSARY.md` names the file
//! of each type that carries a shared concept. This page covers only what
//! holds for the whole crate.
//!
//! # I/O
//!
//! This crate does no I/O, with one exception: [`SystemClock`]
//! (`time::SystemClock`) reads the system's wall clock. It is the only
//! sanctioned way to read the wall clock for a timestamp. A host makes one
//! and passes it down, and library code takes a `&dyn Clock` or
//! `Arc<dyn Clock>` from its caller. `verona-model` and `verona-content`
//! never name `SystemClock`; `crates/verona-core/tests/workspace_layout.rs`
//! checks that.
//!
//! [`SystemClock`]: time::SystemClock
//!
//! # Pure helpers
//!
//! A helper that several crates share joins this crate only as a constructor
//! or method of a type, so that its result carries what it means and the
//! crate stays a vocabulary. [`NormalizedPath::new`] normalizes a path
//! lexically, [`FrontMatter::split`] splits a Markdown file, and
//! [`ByteSize::from_len`] makes a byte count of a buffer's length. A helper
//! that does I/O belongs in the lowest crate that its users depend on.
//!
//! # Value types
//!
//! A value type wraps a primitive so that the compiler tells one concept
//! from another, and, where the concept has a rule, so that holding a value
//! proves the rule was checked. A string-backed value type is one of two
//! kinds.
//!
//! ## Tagging names
//!
//! A **tagging name** is a newtype over `String` with no rule on its value,
//! such as a provider name or the id a provider gave a tool call. It keeps
//! two meanings of one primitive apart and nothing more. It has:
//!
//! - an infallible `new`, `From<String>` and `From<&str>`;
//! - `#[serde(transparent)]`, so it serializes exactly as a bare string.
//!
//! [`string_id!`] defines one.
//!
//! ## Validated strings
//!
//! A **validated string** checks its value when it is built, so code that
//! holds one never checks it again. It has:
//!
//! - `new(..) -> Result<Self, E>`, `TryFrom<String>`, `TryFrom<&str>`, and
//!   `FromStr` so that clap can parse it, all of which run the check;
//! - `#[serde(try_from = "String", into = "String")]`, so deserializing runs
//!   the check too and serializing writes a bare string;
//! - no `From<String>`, because nothing may build one without the check.
//!
//! [`validated_string!`] defines one from a validation function. A type
//! whose construction does more than accept or reject the text, such as
//! one that normalizes it, writes the same shape by hand. So does a type
//! that a constant holds, such as [`EnvVarName`].
//!
//! ## Both kinds
//!
//! - The field is private.
//! - They provide `as_str`, `Display`, `AsRef<str>` and `Borrow<str>`.
//!   `Borrow<str>` lets a map keyed by the type be queried with a `&str`.
//!   It is sound because the derived `Eq`, `Ord` and `Hash` compare and hash
//!   the inner string exactly as `str` does.
//! - Neither implements `Deref`. A `Deref<Target = str>` would let any value
//!   pass wherever a `&str` is accepted, which erases the distinction the
//!   type exists to keep. Call `as_str` where text is needed.
//!
//! ## Secrets
//!
//! A type that holds a secret never derives `Debug`, and implements neither
//! `Debug` nor `Display` in a way that shows the value. Neither macro here is
//! for secrets: both derive `Debug`, and both display the value. Use
//! [`secret::Secret`] for a credential.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

mod approval;
pub use approval::ApprovalId;

mod builtin_tool;
pub use builtin_tool::{BuiltinTool, UnknownBuiltinTool};

mod byte_size;
pub use byte_size::{ApproximateByteSize, ByteSize};

pub mod digest;
pub use digest::{Blake3Digest, ParseDigestError, ParseSpillHandleError, SpillHandle};

mod duration;
pub use duration::{DurationError, Millis, Secs};

mod effort;
pub use effort::ReasoningEffort;

pub mod endpoint;
pub use endpoint::{HttpEndpoint, InvalidEndpoint};

mod env_var;
pub use env_var::{EnvVarName, InvalidEnvVarName};

pub mod error;

pub mod escape;

pub mod fingerprint;
pub use fingerprint::McpDescriptionId;

mod front_matter;
pub use front_matter::{FrontMatter, UnclosedFrontMatter};

mod ignore_file;
pub use ignore_file::{IgnoreFileName, InvalidIgnoreFileName};

mod index;
pub use index::{BlockIndex, SummaryPartIndex};

pub mod layout;

mod line;
pub use line::{LineNumber, LineRange, ReversedLineRange, ZeroLineNumber};

pub mod links;

mod logging;
pub use logging::{
    CONTENT_TARGET, LOG_ENV_VAR, LOG_PRIVATE_ENV_VAR, is_log_private_env_var, log_escape,
};

mod media_type;
pub use media_type::{InvalidMediaType, MediaType};

mod model_id;
pub use model_id::{ClaudeParts, ModelIdParts};

mod money;
pub use money::{MicroUsd, MoneyError, Usd, UsdPerMTok};

mod newtype;

mod path;
pub use path::{AbsolutePath, ConfigRoot, NormalizedPath, NotAbsolute};

mod permission;
pub use permission::{ParsePermissionModeError, PermissionMode};

mod project;
pub use project::ProjectId;

mod provider;
pub use provider::{
    ANTHROPIC_ADAPTER, ANTHROPIC_NAMESPACE, AdapterId, BindingNamespace, GOOGLE_ADAPTER,
    GOOGLE_NAMESPACE, ModelId, OPENAI_ADAPTER, OPENAI_NAMESPACE, ProviderFileId, ProviderId,
    ProviderRequestId, ReasoningItemId,
};

pub mod resource;

mod role;
pub use role::RoleId;

pub mod secret;

pub mod time;

mod tokens;
pub use tokens::{BaselineTokens, BilledTokens};

mod tool_call;
pub use tool_call::{ServerToolCallId, ToolCallId};

pub mod tool_name;
pub use tool_name::{InvalidToolNamespace, ToolName, ToolNameParts, ToolNamespace};
