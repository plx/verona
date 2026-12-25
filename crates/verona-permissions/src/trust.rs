//! Host-owned trust decisions for an exact checkout root (#184).

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use verona_config::paths::{StorageLayout, project_key};
use verona_types::ConfigRoot;

/// A recorded answer, or a checkout for which the person has never answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustStatus {
    /// No matching host record exists. Project executables and grants are gated.
    Unknown,
    /// A person declined or revoked trust for this checkout.
    Declined,
    /// A person explicitly trusted this checkout.
    Trusted,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u8,
    root: Vec<u8>,
    trusted: bool,
}

/// The decision for one canonical working tree. Linked worktrees each have
/// their own trust decision, even when they share private project settings.
#[derive(Debug, Clone)]
pub struct WorkspaceTrust {
    root: PathBuf,
    record: PathBuf,
}

impl WorkspaceTrust {
    /// Resolve the exact checkout root and locate its record outside the
    /// checkout in Verona's host state directory. Reading creates no files.
    ///
    /// # Errors
    ///
    /// Fails if the supplied directory cannot be resolved.
    pub fn new(layout: &StorageLayout, checkout: &ConfigRoot) -> io::Result<Self> {
        let root = checkout.as_path().canonicalize()?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "trust requires a directory",
            ));
        }
        let record = layout
            .state_dir()
            .join("workspace-trust")
            .join(format!("{}.json", project_key(&root)));
        Ok(Self { root, record })
    }

    /// The exact directory shown to the person when requesting trust.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Read the current decision. Invalid records return an error before
    /// project-controlled settings can acquire authority.
    ///
    /// # Errors
    ///
    /// Returns a filesystem or validation error for an unreadable, malformed
    /// or mismatched host record.
    pub fn status(&self) -> io::Result<TrustStatus> {
        let content = match fs::read(&self.record) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(TrustStatus::Unknown),
            Err(err) => return Err(err),
        };
        let record: Record = serde_json::from_slice(&content).map_err(io::Error::other)?;
        if record.version != 1 || record.root != self.root.as_os_str().as_encoded_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trust record does not identify this checkout",
            ));
        }
        Ok(if record.trusted {
            TrustStatus::Trusted
        } else {
            TrustStatus::Declined
        })
    }

    /// Atomically save the person's explicit answer in host state.
    ///
    /// # Errors
    ///
    /// Fails if the host state directory or the completed record cannot be
    /// created, flushed or replaced.
    pub fn decide(&self, trusted: bool) -> io::Result<()> {
        let parent = self.record.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing trust record directory",
            )
        })?;
        fs::create_dir_all(parent)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        serde_json::to_writer(
            &mut temp,
            &Record {
                version: 1,
                root: self.root.as_os_str().as_encoded_bytes().to_vec(),
                trusted,
            },
        )
        .map_err(io::Error::other)?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist(&self.record)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_testkit::checkout::config_root;

    fn trust(layout: &StorageLayout, checkout: &Path) -> WorkspaceTrust {
        WorkspaceTrust::new(layout, &config_root(checkout)).unwrap()
    }

    #[test]
    fn records_are_host_owned_per_checkout_and_validated_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::under_home(tmp.path().join("host"));
        let make = |name| {
            let root = tmp.path().join(name);
            fs::create_dir(&root).unwrap();
            trust(&layout, &root)
        };
        let one = make("project.one");
        let two = make("project.two");
        assert_eq!(one.status().unwrap(), TrustStatus::Unknown);
        assert!(!layout.state_dir().exists());
        fs::create_dir(one.root.join(".verona")).unwrap();
        fs::write(
            one.root.join(".verona/config.toml"),
            "[trust]\ntrusted=true\n",
        )
        .unwrap();
        assert_eq!(one.status().unwrap(), TrustStatus::Unknown);
        one.decide(true).unwrap();
        assert_eq!(
            trust(&layout, &one.root.join(".")).status().unwrap(),
            TrustStatus::Trusted
        );
        assert_eq!(two.status().unwrap(), TrustStatus::Unknown);
        two.decide(false).unwrap();
        assert_eq!(two.status().unwrap(), TrustStatus::Declined);
        assert_eq!(one.status().unwrap(), TrustStatus::Trusted);
        fs::copy(&one.record, &two.record).unwrap();
        assert!(two.status().is_err());
        fs::write(&one.record, "partial").unwrap();
        assert!(one.status().is_err());
    }

    #[test]
    fn a_record_is_named_by_the_key_of_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::under_home(tmp.path().join("host"));
        let root = tmp.path().join("project.one");
        fs::create_dir(&root).unwrap();
        let state = layout.project(&root).unwrap();
        let record = trust(&layout, &root).record;
        assert_eq!(
            record.strip_prefix(layout.state_dir()).unwrap(),
            Path::new(&format!("workspace-trust/{}.json", state.key()))
        );
        assert!(
            state.key().as_str().starts_with("project.one-"),
            "{record:?}"
        );
    }

    #[test]
    fn linked_worktrees_share_personal_settings_but_have_independent_trust() {
        use verona_config::personal::ProjectIdentity;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let main = root.join("main");
        let linked = root.join("feature");
        let admin = main.join(".git/worktrees/feature");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir(&linked).unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        fs::write(
            admin.join("gitdir"),
            linked.join(".git").to_string_lossy().as_bytes(),
        )
        .unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        let layout = StorageLayout::under_home(root.join("host"));
        let checkout = ProjectIdentity::resolve(&main).unwrap();
        let worktree = ProjectIdentity::resolve(&linked).unwrap();
        assert!(worktree.is_linked_worktree());
        assert_eq!(
            layout.personal_file(&checkout),
            layout.personal_file(&worktree)
        );
        trust(&layout, &main).decide(true).unwrap();
        assert_eq!(
            trust(&layout, &linked).status().unwrap(),
            TrustStatus::Unknown
        );
    }

    proptest! {
        #[test]
        fn reopening_observes_only_the_last_answer(answers in prop::collection::vec(any::<bool>(), 0..10)) {
            let tmp = tempfile::tempdir().unwrap();
            let layout = StorageLayout::under_home(tmp.path().join("home"));
            let mut expected = TrustStatus::Unknown;
            for answer in answers {
                trust(&layout, tmp.path()).decide(answer).unwrap();
                expected = if answer { TrustStatus::Trusted } else { TrustStatus::Declined };
            }
            prop_assert_eq!(trust(&layout, tmp.path()).status().unwrap(), expected);
        }
    }
}
