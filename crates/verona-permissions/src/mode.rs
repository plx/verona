//! Permission modes. Owned by #66 (Permission rules, modes, and matcher).
//!
//! A mode sets the baseline for calls that no rule settles. Rules sit on
//! top of it: a deny rule blocks in every mode and an ask rule asks in every
//! mode. [`crate::matcher`] documents the full order.
//!
//! The mode itself is [`verona_types::PermissionMode`], which the client
//! protocol and the CLI share. This module keeps its old names as
//! deprecated aliases (#777).

/// Moved to [`verona_types::PermissionMode`].
#[deprecated(note = "use verona_types::PermissionMode (#777)")]
pub type Mode = verona_types::PermissionMode;

/// Moved to [`verona_types::ParsePermissionModeError`].
#[deprecated(note = "use verona_types::ParsePermissionModeError (#777)")]
pub type ParseModeError = verona_types::ParsePermissionModeError;
