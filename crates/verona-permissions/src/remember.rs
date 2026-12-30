//! Writes explicitly remembered approvals to their selected settings layer (#214).

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use serde::Deserialize;
use tempfile::NamedTempFile;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table};
use verona_config::{
    load::project_file, lock::FileLock, paths::StorageLayout, personal::ProjectIdentity,
    schema::PERMISSIONS,
};

use crate::{
    approval::{RememberScope, RememberedRule},
    rule::{Layer, Rule, RuleSet},
};

/// The settings files used by the host which collected an approval. Project
/// scope uses private settings shared across a person's linked worktrees.
/// Shared-project scope writes the selected checkout's project configuration.
#[derive(Debug, Clone)]
pub struct ApprovalFiles {
    user: PathBuf,
    personal: PathBuf,
    checkout: ProjectIdentity,
    profile: Option<String>,
    workspace_trusted: bool,
    recent: Arc<Mutex<RuleSet>>,
}

impl ApprovalFiles {
    /// Use the same storage layout and project root as the configuration loader.
    #[must_use]
    pub fn new(layout: &StorageLayout, checkout: ProjectIdentity) -> Self {
        Self {
            user: layout.user_file(),
            personal: layout.personal_file(&checkout),
            checkout,
            profile: None,
            workspace_trusted: false,
            recent: Arc::default(),
        }
    }

    /// Select the loader's active profile. A file whose profile replaces its
    /// base rules receives the grant in the effective profile array.
    #[must_use]
    pub fn with_profile(mut self, profile: Option<&str>) -> Self {
        self.profile = profile.map(str::to_owned);
        self
    }

    /// Use the host's checkout decision when applying shared-project grants to
    /// new sessions in this engine. User and personal grants always apply.
    #[must_use]
    pub fn with_workspace_trust(mut self, trusted: bool) -> Self {
        self.workspace_trusted = trusted;
        self
    }

    /// Add this approval to its file, retaining existing comments and rules.
    /// Identical existing grants are left alone. Session grants live in their
    /// journal, so writing one here performs no filesystem operation.
    ///
    /// # Errors
    ///
    /// Reports inaccessible paths, invalid existing policy, and failed writes.
    /// Shared checkout settings cannot redirect writes through a symlink.
    pub fn persist(&self, approval: &RememberedRule) -> Result<(), RememberError> {
        let mut path = match approval.scope {
            RememberScope::Session => return Ok(()),
            RememberScope::User => self.user.clone(),
            RememberScope::Project => self.personal.clone(),
            RememberScope::SharedProject => project_file(self.checkout.root()),
        };
        let shared = approval.scope == RememberScope::SharedProject;
        if shared && let Some(parent) = path.parent().filter(|p| p.is_symlink()) {
            return Err(RememberError::SharedLink(parent.to_owned()));
        }
        if path.is_symlink() {
            if shared {
                return Err(RememberError::SharedLink(path));
            }
            path = path.canonicalize().map_err(|source| RememberError::Io {
                path: path.clone(),
                source,
            })?;
        }
        let header = (approval.scope == RememberScope::Project).then(|| self.checkout.header());
        write_rule(
            &path,
            &approval.rule,
            header.as_deref().unwrap_or(""),
            self.profile.as_deref(),
        )?;
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        if !recent.layer(approval.layer()).contains(&approval.rule) {
            approval.apply(&mut recent);
        }
        Ok(())
    }

    /// Add host grants issued since this running engine loaded its settings.
    /// Every candidate must still exist in its selected file. Shared-project
    /// allowances must pass through the host's normal checkout trust policy.
    ///
    /// # Errors
    ///
    /// Returns a configuration or filesystem error if a previously updated
    /// host file exists but cannot be read as permission rules.
    pub fn include_recent(&self, rules: &mut RuleSet) -> Result<(), RememberError> {
        let recent = self
            .recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let project = project_file(self.checkout.root());
        for (layer, path) in [
            (Layer::User, &self.user),
            (Layer::Personal, &self.personal),
            (Layer::Project, &project),
        ] {
            if layer == Layer::Project && !self.workspace_trusted {
                continue;
            }
            let issued = recent.layer(layer);
            if issued.is_empty() {
                continue;
            }
            let text = match fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(RememberError::Io {
                        path: path.clone(),
                        source,
                    });
                }
            };
            let (_, _, effective) =
                parse_rules(&text, self.profile.as_deref()).map_err(|detail| {
                    RememberError::Config {
                        path: path.clone(),
                        detail,
                    }
                })?;
            for rule in issued {
                if effective.contains(rule) && !rules.layer(layer).contains(rule) {
                    rules.push(layer, rule.clone());
                }
            }
        }
        Ok(())
    }
}

/// Error persisting an approved permission rule.
#[derive(Debug, thiserror::Error)]
pub enum RememberError {
    /// File access, locking, or atomic replacement failed.
    #[error("could not update remembered approvals at {path}")]
    Io {
        /// Target configuration.
        path: PathBuf,
        /// Filesystem error.
        source: io::Error,
    },
    /// A symlink would change the destination of a shared-project grant.
    #[error("shared-project settings must point to the checkout's own file: {0}")]
    SharedLink(PathBuf),
    /// Existing TOML or an existing rule could not be read.
    #[error("invalid permission configuration in {path}: {detail}")]
    Config {
        /// Target configuration.
        path: PathBuf,
        /// Diagnostic from the TOML parser.
        detail: String,
    },
    /// A persistent choice requires a host-provided destination.
    #[error("the host has no settings files for remembering an approval in {0:?} scope")]
    NoDestination(RememberScope),
}

#[expect(
    clippy::disallowed_methods,
    reason = "verona-core's persist_approval runs ApprovalFiles::persist in spawn_blocking"
)]
fn write_rule(
    path: &Path,
    rule: &Rule,
    header: &str,
    profile: Option<&str>,
) -> Result<(), RememberError> {
    let io = |source| RememberError::Io {
        path: path.to_owned(),
        source,
    };
    let parent = path.parent().ok_or_else(|| {
        io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a settings file",
        ))
    })?;
    fs::create_dir_all(parent).map_err(io)?;
    // A separate lock remains valid across atomic replacements of the data file.
    let lock_path = path.with_file_name(format!(
        ".{}.lock",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(io)?;
    lock.lock().map_err(io)?;
    let _lock = FileLock::new(lock);
    let (text, permissions) = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => (
            fs::read_to_string(path).map_err(io)?,
            Some(metadata.permissions()),
        ),
        Ok(_) => {
            return Err(io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular settings file",
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (header.to_owned(), None),
        Err(error) => return Err(io(error)),
    };
    let Some(updated) = append(&text, rule, profile).map_err(|detail| RememberError::Config {
        path: path.to_owned(),
        detail,
    })?
    else {
        return Ok(());
    };
    let mut temp = NamedTempFile::new_in(parent).map_err(io)?;
    temp.write_all(updated.as_bytes()).map_err(io)?;
    if let Some(permissions) = permissions {
        temp.as_file().set_permissions(permissions).map_err(io)?;
    }
    temp.as_file().sync_all().map_err(io)?;
    temp.persist(path).map_err(|err| io(err.error))?;
    #[cfg(unix)]
    fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(io)?;
    Ok(())
}

#[derive(Default, Deserialize)]
struct PermissionConfig {
    #[serde(default)]
    permissions: Rules,
}

#[derive(Default, Deserialize)]
struct Rules {
    #[serde(default)]
    rules: Vec<Rule>,
}

/// Resolve the same-file array override used by the config loader, preserving
/// the parsed document for an in-place edit of the selected destination.
fn parse_rules<'a>(
    text: &str,
    profile: Option<&'a str>,
) -> Result<(DocumentMut, Option<&'a str>, Vec<Rule>), String> {
    let doc = text.parse::<DocumentMut>().map_err(|err| err.to_string())?;
    let selected = profile.filter(|name| {
        doc.get("profiles")
            .and_then(|profiles| profiles.get(name))
            .is_some()
    });
    let mut destination = None;
    if let Some(name) = selected {
        let table = doc["profiles"][name]
            .as_table_like()
            .ok_or("selected profile must be a table")?;
        if let Some(permissions) = table.get(PERMISSIONS.name)
            && permissions
                .as_table_like()
                .ok_or("profile permissions must be a table")?
                .contains_key("rules")
        {
            destination = Some(name);
        }
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "the error is the value itself, and the check above found a table"
    )]
    let effective = match destination {
        None => doc.clone(),
        Some(name) => doc["profiles"][name]
            .clone()
            .into_table()
            .map_err(|_| "profile must be a table")?
            .into(),
    };
    let parsed: PermissionConfig =
        toml_edit::de::from_document(effective).map_err(|error| error.to_string())?;
    Ok((doc, destination, parsed.permissions.rules))
}

fn append(text: &str, rule: &Rule, profile: Option<&str>) -> Result<Option<String>, String> {
    let (mut doc, destination, existing) = parse_rules(text, profile)?;
    if existing.contains(rule) {
        return Ok(None);
    }
    // TOML stores a comment-only file as trailing trivia. Keep it above the
    // first rule, including the project identity header in a new personal file.
    let mut prefix = String::new();
    if doc.is_empty() && !text.is_empty() {
        prefix.push_str(text);
        if !prefix.ends_with('\n') {
            prefix.push('\n');
        }
        doc.set_trailing("");
    }
    let table = toml_edit::ser::to_document(rule)
        .map_err(|err| err.to_string())?
        .into_table();
    let target: &mut dyn toml_edit::TableLike = match destination {
        Some(name) => doc["profiles"][name]
            .as_table_like_mut()
            .ok_or("profile must be a table")?,
        None => doc.as_table_mut(),
    };
    let permissions = target
        .entry(PERMISSIONS.name)
        .or_insert_with(|| Item::Table(Table::new()));
    let inline = permissions.is_inline_table();
    let rules = permissions
        .as_table_like_mut()
        .ok_or("permissions must be a table")?
        .entry("rules")
        .or_insert_with(|| {
            if inline {
                Item::Value(Array::new().into())
            } else {
                Item::ArrayOfTables(ArrayOfTables::new())
            }
        });
    if let Some(tables) = rules.as_array_of_tables_mut() {
        tables.push(table);
    } else if let Some(array) = rules.as_array_mut() {
        array.push(table.into_inline_table());
    } else {
        return Err("permissions.rules must be an array".into());
    }
    prefix.push_str(&doc.to_string());
    Ok(Some(prefix))
}

#[cfg(test)]
mod tests;
