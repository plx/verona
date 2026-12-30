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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::RoleId;

    #[test]
    fn the_id_keeps_the_bare_string_form() {
        let role = RoleId::new("main");
        assert_eq!(serde_json::to_string(&role).unwrap(), r#""main""#);
        let back: RoleId = serde_json::from_str(r#""main""#).unwrap();
        assert_eq!(back, role);
    }

    #[test]
    fn a_map_keyed_by_the_id_is_found_by_str() {
        let roles = BTreeMap::from([(RoleId::new("main"), 1)]);
        assert_eq!(roles.get("main"), Some(&1));
    }
}
