//! The ids a provider gives tool calls: [`ToolCallId`] for a call to a tool
//! the harness runs, and [`ServerToolCallId`] for a call to a tool the
//! provider runs.
//!
//! Owned by #764: Type tool call ids in content blocks: `ToolCallId` and
//! `ServerToolCallId`.
//!
//! Both are tagging names. The provider chooses the text, and the harness
//! never checks it: it only pairs a result with the call it answers, so two
//! ids are equal exactly when their text is. The two types keep the two
//! namespaces apart, so one kind of id cannot stand in for the other:
//!
//! ```
//! use verona_types::{ServerToolCallId, ToolCallId};
//!
//! fn answers(call: &ToolCallId, result_names: &ToolCallId) -> bool {
//!     call == result_names
//! }
//!
//! let call = ToolCallId::new("toolu_01A");
//! let server_call = ServerToolCallId::new("srvtoolu_01B");
//! # let _ = &server_call;
//! assert!(answers(&call, &ToolCallId::new("toolu_01A")));
//! ```
//!
//! A server tool call id is not a tool call id:
//!
//! ```compile_fail,E0308
//! use verona_types::{ServerToolCallId, ToolCallId};
//!
//! fn answers(call: &ToolCallId, result_names: &ToolCallId) -> bool {
//!     call == result_names
//! }
//!
//! let call = ToolCallId::new("toolu_01A");
//! let server_call = ServerToolCallId::new("srvtoolu_01B");
//! # let _ = &server_call;
//! assert!(answers(&call, &server_call));
//! ```
//!
//! Stable rustdoc does not check which error a `compile_fail` example hits.
//! CI's pinned-nightly job checks the error code each one names (#849), but
//! not the line that hits it. The two examples differ only in their last
//! line, so the second fails there and nowhere else.
//!
//! # Rules
//!
//! - Accept any string. A decoder takes the provider's text as it is, and
//!   a recorded block reads back whatever id it holds, so neither type
//!   gains a check.
//! - Keep the two types apart. Neither converts into the other.
//! - Keep the bare-string serde form that `string_id!` gives.
//!   `verona-protocol` re-exports `ToolCallId`, so `just protocol-bindings`
//!   leaves no diff.

crate::string_id! {
    /// The provider's id for a call to a tool the harness runs, such as
    /// `toolu_01A…` or `call_…`. The model uses it to match a result to its
    /// call.
    ///
    /// In `verona-content`, `ToolCallBlock.id` carries it, and the
    /// `ToolResultBlock.call_id` of the result that answers the call holds
    /// the same id. Any string is accepted: a decoder takes the provider's
    /// text as it is. The harness also mints a few ids of its own for calls
    /// that no model made, such as an after-edit check; `verona-core` names
    /// each one where it mints it.
    ///
    /// It is not a [`ServerToolCallId`], which names a call to a tool the
    /// provider runs.
    pub struct ToolCallId(String);
}

crate::string_id! {
    /// The provider's id for a call to a tool it runs on its own servers,
    /// such as web search or code execution.
    ///
    /// In `verona-content`, `ServerToolCallBlock.id` carries it, and the
    /// `ServerToolResultBlock.call_id` of the result that answers the call
    /// holds the same id. `ToolCaller.call_id` is one too: it names the
    /// server tool call whose code made a call, as in programmatic tool
    /// calling, where code execution calls the harness's tools. Any string
    /// is accepted.
    ///
    /// It is not a [`ToolCallId`], which names a call to a tool the harness
    /// runs, even when the two ids appear on the same block.
    pub struct ServerToolCallId(String);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{ServerToolCallId, ToolCallId};

    #[test]
    fn both_ids_keep_the_bare_string_form() {
        let call = ToolCallId::new("toolu_01A");
        let server = ServerToolCallId::new("srvtoolu_01B");
        assert_eq!(
            serde_json::to_string(&(&call, &server)).unwrap(),
            r#"["toolu_01A","srvtoolu_01B"]"#
        );
        let back: (ToolCallId, ServerToolCallId) =
            serde_json::from_str(r#"["toolu_01A","srvtoolu_01B"]"#).unwrap();
        assert_eq!(back, (call, server));
    }

    #[test]
    fn a_map_keyed_by_a_call_id_is_found_by_str() {
        let calls = HashMap::from([(ToolCallId::new("call_1"), 1)]);
        assert_eq!(calls.get("call_1"), Some(&1));
        assert_eq!(calls.get(&ToolCallId::new("call_1")), Some(&1));
        assert_eq!(calls.get("call_2"), None);
    }
}
