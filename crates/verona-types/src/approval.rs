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
//! - Make an approval id from an operation, and read the operation from an
//!   approval id, only with the functions in `verona_model::id`, so that all
//!   the crates that compare the two use the same text.
//! - Give each question an id of its own. The engine settles a question by
//!   its id alone, so with a shared id a late answer to one question settles
//!   the other, which the person may not have seen (#1460).
//! - Keep the bare-string serde form that `string_id!` gives. Recorded
//!   approvals hold it, and `verona-protocol` re-exports `ApprovalId`, so
//!   `just protocol-bindings` leaves no diff.

crate::string_id! {
    /// Names one approval request: one question to a person about an
    /// operation. The answer names the same id.
    ///
    /// The question whether an operation may run has the text of its
    /// `verona_model::id::OperationId`. A scope tool can ask a second
    /// question, about the change to the scope, once the first is settled.
    /// That question has another id, which
    /// `verona_model::id::OperationId::scope_change_approval` makes.
    ///
    /// ACP reads the operation from both ids with
    /// `verona_model::id::OperationId::of_approval`, so that a pending
    /// approval and the tool call that it is about are one tool call to the
    /// editor.
    ///
    /// It is not a [`ToolCallId`](crate::ToolCallId), which the provider
    /// chooses.
    pub struct ApprovalId(String);
}
