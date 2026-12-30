//! The id of a project: [`ProjectId`].
//!
//! Owned by #784: Typed project id and project key, with the spec wording
//! settled first.
//!
//! The data-model spec names this id (section 2), so spec-facing code takes it
//! from `verona_model::id`, which re-exports it. It is defined here because
//! `verona-config`, which does not depend on `verona-model`, makes the ids.
//!
//! # Rules
//!
//! - Accept any string. A session reads back whatever id it recorded, also
//!   one such as `github.com/plx/verona`, so the type gains no check.
//! - Do not name a directory with an id that a journal holds. Its text can
//!   have a `/` or be `..`. `StorageLayout::project_data_by_id` in
//!   `verona-config` refuses such an id.
//! - Keep the bare-string serde form that `string_id!` gives. The journal and
//!   `verona usage --json` hold it.

crate::string_id! {
    /// Names a project: the owner of a set of sessions, their content objects
    /// and shared stores (data-model spec, sections 2 and 3.7).
    ///
    /// Each session records the id of its project, and the project's data
    /// directory, `<data>/projects/<project_id>`, has the same name. For a
    /// project on this machine, `ProjectSource::project_id` in `verona-config`
    /// makes the id, such as `verona-` and 16 hex digits.
    ///
    /// It is not `verona-config`'s `ProjectKey`, which names the project's
    /// personal settings and the trust record of a checkout. A session does not
    /// record that key.
    pub struct ProjectId(String);
}

#[cfg(test)]
mod tests {
    use super::ProjectId;

    #[test]
    fn a_project_id_is_any_string_and_is_written_as_that_string() {
        for text in ["verona-691889fcb8e66f2b", "github.com/plx/verona", ""] {
            let id = ProjectId::new(text);
            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(json, serde_json::to_string(text).unwrap());
            assert_eq!(serde_json::from_str::<ProjectId>(&json).unwrap(), id);
        }
    }
}
