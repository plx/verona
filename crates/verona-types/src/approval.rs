//! The id of an approval request: [`ApprovalId`].
//!
//! Owned by #780: One `ApprovalId`, and a `ClientCommandId` distinct from the
//! model's `CommandId`.
//!
//! # Rules
//!
//! - Accept any string. A client sends an id back as it got it, and a
//!   recorded answer reads back whatever id it holds, so the type gains no
//!   check.
//! - Make an approval id from an operation only with the
//!   `From<OperationId>` impl in `verona_model::id`, so that all the crates
//!   that compare the two use the same text.
//! - Keep the bare-string serde form that `string_id!` gives. Recorded
//!   approvals hold it, and `verona-protocol` re-exports `ApprovalId`, so
//!   `just protocol-bindings` leaves no diff.

crate::string_id! {
    /// Names one approval request: one question to a person about an
    /// operation. The answer names the same id.
    ///
    /// The engine uses the text of the `verona_model::id::OperationId` that
    /// the approval is about. ACP relies on that: a pending approval and the
    /// tool call that follows it are one tool call to the editor because
    /// both have this id.
    ///
    /// Two questions about one operation therefore have the same id. A scope
    /// tool can ask twice: for permission to run, and then for the change to
    /// the scope. The second question comes only after the first is settled,
    /// so no two open questions share an id.
    ///
    /// It is not a [`ToolCallId`](crate::ToolCallId), which the provider
    /// chooses.
    pub struct ApprovalId(String);
}
