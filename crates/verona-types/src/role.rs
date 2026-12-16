//! The name of a role: [`RoleId`].
//!
//! Owned by #759: Move `ProviderId`, `ModelId` and `RoleId` into `verona-types`
//! and delete the duplicates.

crate::string_id! {
    /// The name of a role, such as `main`, `summarizer` or a user's own `reviewer`.
    ///
    /// Any string is a valid role id. The resolver treats ids as opaque and
    /// compares them exactly.
    pub struct RoleId(String);
}
