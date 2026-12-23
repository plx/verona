//! Owned by #60: Discover and load AGENTS.md and CLAUDE.md.
//!
//! Loading reads the files that discovery found and records exactly what
//! was loaded as an [`InstructionSnapshot`].
//!
//! # Size cap
//!
//! The cap, [`DEFAULT_CAP_BYTES`] unless set, limits the total bytes of file
//! content placed in [`InstructionSnapshot::text`]. Provenance headers and
//! truncation markers do not count against it. Files are filled in load
//! order, so when the cap is reached the closest files are the ones cut.
//! The cut falls on a UTF-8 character boundary. Every discovered file is
//! still listed, with its full digest and size and a truncation flag, and
//! the snapshot carries a [`Truncation`] record whenever anything was cut.
//!
//! # Text layout
//!
//! Each included file is introduced by a provenance header,
//! `<!-- source: PATH (SCOPE) -->`, followed by its content. A file that was
//! cut is followed by `<!-- truncated: included N of M bytes -->`. Files are
//! separated by a blank line. Content that is not valid UTF-8 is decoded
//! lossily; the digest is always of the raw bytes.
//!
//! # Digest
//!
//! [`InstructionSnapshot::digest`] is a BLAKE3 hash, serialized
//! `blake3:<hex>`, over a versioned, length-prefixed encoding of the cap,
//! every file record, every skipped record, and the text. The encoding
//! writes each file's digest in that prefixed form. It depends only on
//! those values, so the same files at the same paths always give the same
//! digest.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use verona_types::{Blake3Digest, ByteSize};

use crate::discover::{Candidate, DiscoverError, InstructionScope, SearchPlan, SkippedFile};

/// The default cap on instruction content: 32 KiB.
pub const DEFAULT_CAP_BYTES: u64 = 32 * 1024;

/// Domain separator for the snapshot digest encoding. Change it when the
/// encoding changes.
const SNAPSHOT_DIGEST_DOMAIN: &[u8] = b"verona-instructions/snapshot/v1\0";

/// One instruction file that was loaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionFile {
    /// The file's path as discovered.
    pub path: PathBuf,
    /// Where the file came from.
    pub scope: InstructionScope,
    /// BLAKE3 digest of the file's full raw bytes, serialized as
    /// `blake3:<hex>`.
    #[serde(with = "verona_types::digest::prefixed")]
    pub digest: Blake3Digest,
    /// The file's size in bytes.
    pub size: u64,
    /// Bytes of the file's decoded text placed in the snapshot text.
    pub included_bytes: u64,
    /// Whether the size cap cut this file short or left it out.
    pub truncated: bool,
}

/// What the size cap cut from a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Truncation {
    /// The cap that applied, in bytes.
    pub cap_bytes: ByteSize,
    /// Total decoded content bytes across all files before the cap.
    pub requested_bytes: u64,
    /// Content bytes placed in the text.
    pub included_bytes: u64,
    /// Content bytes left out.
    pub omitted_bytes: u64,
}

/// A record of exactly which instruction files were loaded and the text
/// they produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionSnapshot {
    /// Every file loaded, in load order, including files the cap cut.
    pub files: Vec<InstructionFile>,
    /// Instruction file names that existed but could not be loaded.
    pub skipped: Vec<SkippedFile>,
    /// The concatenated text with provenance headers.
    pub text: String,
    /// The size cap that applied, in bytes.
    pub cap_bytes: ByteSize,
    /// Present when the cap cut anything.
    pub truncation: Option<Truncation>,
    /// Digest of the snapshot, serialized as `blake3:<hex>`. See the module
    /// docs.
    #[serde(with = "verona_types::digest::prefixed")]
    pub digest: Blake3Digest,
}

impl InstructionSnapshot {
    /// Builds a snapshot from already-read contents, in order, applying the
    /// cap and computing every digest.
    ///
    /// Each entry is a discovered file and its raw bytes.
    #[must_use]
    pub fn assemble(
        contents: Vec<(Candidate, Vec<u8>)>,
        skipped: Vec<SkippedFile>,
        cap_bytes: u64,
    ) -> Self {
        let mut files = Vec::with_capacity(contents.len());
        let mut sections = Vec::new();
        let cap_bytes = ByteSize::new(cap_bytes);
        let mut remaining = cap_bytes;
        let mut requested: u64 = 0;
        let mut included_total: u64 = 0;

        for (candidate, bytes) in contents {
            let decoded = String::from_utf8_lossy(&bytes);
            let full_len = ByteSize::from_len(decoded.len()).get();
            requested = requested.saturating_add(full_len);
            let take = decoded.floor_char_boundary(remaining.to_usize().unwrap_or(usize::MAX));
            let included = &decoded[..take];
            let included_bytes = ByteSize::from_len(included.len()).get();
            remaining = ByteSize::new(remaining.get() - included_bytes);
            included_total += included_bytes;
            let truncated = included_bytes < full_len;

            if !included.is_empty() {
                let mut section = format!(
                    "<!-- source: {} ({}) -->\n{included}",
                    candidate.path.display(),
                    candidate.scope.as_str(),
                );
                if !section.ends_with('\n') {
                    section.push('\n');
                }
                if truncated {
                    let _ = writeln!(
                        section,
                        "<!-- truncated: included {included_bytes} of {full_len} bytes -->"
                    );
                }
                sections.push(section);
            }

            files.push(InstructionFile {
                path: candidate.path,
                scope: candidate.scope,
                digest: digest_bytes(&bytes),
                size: ByteSize::from_len(bytes.len()).get(),
                included_bytes,
                truncated,
            });
        }

        let truncation = (included_total < requested).then_some(Truncation {
            cap_bytes,
            requested_bytes: requested,
            included_bytes: included_total,
            omitted_bytes: requested - included_total,
        });

        let text = sections.join("\n");
        let digest = snapshot_digest(cap_bytes, &files, &skipped, &text);
        Self {
            files,
            skipped,
            text,
            cap_bytes,
            truncation,
            digest,
        }
    }

    /// Computes the snapshot digest from the snapshot's other fields.
    ///
    /// [`InstructionSnapshot::digest`] holds this value for a snapshot built
    /// by this crate, so comparing the two detects a changed record.
    #[must_use]
    pub fn compute_digest(&self) -> Blake3Digest {
        snapshot_digest(self.cap_bytes, &self.files, &self.skipped, &self.text)
    }

    /// Whether the snapshot loaded nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Whether the snapshot lists a file at `path`, compared after
    /// resolving both paths.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.resolved_paths().contains(&target)
    }

    /// The resolved paths of every file the snapshot lists.
    fn resolved_paths(&self) -> HashSet<PathBuf> {
        self.files
            .iter()
            .map(|file| std::fs::canonicalize(&file.path).unwrap_or_else(|_| file.path.clone()))
            .collect()
    }
}

/// An error that stops loading as a whole.
#[derive(Debug, Error)]
pub enum LoadError {
    /// Discovery failed.
    #[error(transparent)]
    Discover(#[from] DiscoverError),
}

/// Loads instruction files for a working directory.
///
/// ```no_run
/// use verona_instructions::InstructionLoader;
///
/// let snapshot = InstructionLoader::new("/work/repo/crate")
///     .with_user_dir("/home/me/.config/verona")
///     .load()?;
/// println!("{} ({} files)", snapshot.digest.to_prefixed(), snapshot.files.len());
/// # Ok::<(), verona_instructions::LoadError>(())
/// ```
#[derive(Debug, Clone)]
pub struct InstructionLoader {
    cwd: PathBuf,
    root: Option<PathBuf>,
    user_dir: Option<PathBuf>,
    cap_bytes: u64,
    import_settings: crate::imports::InstructionSettings,
    harness_homes: crate::layouts::HarnessHomes,
}

impl InstructionLoader {
    /// A loader for `cwd`, with git root detection, no user directory, and
    /// the default cap.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            root: None,
            user_dir: None,
            cap_bytes: DEFAULT_CAP_BYTES,
            import_settings: crate::imports::InstructionSettings::default(),
            harness_homes: crate::layouts::HarnessHomes::default(),
        }
    }

    /// Uses `root` as the project root, such as a workspace root, instead of
    /// the git root. Ignored if it does not contain the working directory.
    #[must_use]
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Loads user-level instruction files from `dir`, the user's
    /// configuration directory.
    #[must_use]
    pub fn with_user_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.user_dir = Some(dir.into());
        self
    }

    /// Choose same-directory precedence and host-authorized external imports.
    #[must_use]
    pub fn with_settings(mut self, settings: crate::imports::InstructionSettings) -> Self {
        self.import_settings = settings;
        self
    }

    /// Include the supplied host-level Claude and Codex instruction roots.
    /// The home directory in `homes` is also where a leading `~` in an `@`
    /// import points; without one, such imports are skipped.
    #[must_use]
    pub fn with_harness_homes(mut self, homes: crate::layouts::HarnessHomes) -> Self {
        self.harness_homes = homes;
        self
    }

    /// Describe the external paths visible to this loader, including
    /// disabled sources. The list includes skill and MCP configuration paths.
    ///
    /// # Errors
    ///
    /// Returns an error if the working directory cannot be resolved.
    pub fn harness_layouts(&self) -> Result<crate::layouts::LayoutReport, LoadError> {
        Ok(self
            .plan()?
            .harness_layouts(&self.harness_homes, self.import_settings.sources))
    }

    /// Sets the cap on instruction content, in bytes.
    #[must_use]
    pub fn with_cap_bytes(mut self, cap_bytes: u64) -> Self {
        self.cap_bytes = cap_bytes;
        self
    }

    /// Resolves the directories this loader searches.
    ///
    /// # Errors
    ///
    /// Returns an error if the working directory cannot be resolved.
    pub fn plan(&self) -> Result<SearchPlan, LoadError> {
        Ok(SearchPlan::new(
            &self.cwd,
            self.root.as_deref(),
            self.user_dir.as_deref(),
        )?)
    }

    /// Discovers and reads the instruction files for the working directory.
    ///
    /// A file that cannot be read is recorded in
    /// [`InstructionSnapshot::skipped`] rather than failing the load.
    ///
    /// # Errors
    ///
    /// Returns an error if the working directory cannot be resolved.
    pub fn load(&self) -> Result<InstructionSnapshot, LoadError> {
        let plan = self.plan()?;
        let discovery = plan.discover_ordered(&self.import_settings, &self.harness_homes);
        Ok(crate::imports::read(
            &plan,
            discovery,
            &self.import_settings,
            self.harness_homes.home.as_deref(),
            HashSet::new(),
            self.cap_bytes,
        ))
    }

    /// Loads the closest instruction files for `path`, a file or directory
    /// touched later in the session, leaving out files `loaded` already has.
    ///
    /// Searches from `path` up to the project root and stops at the first
    /// directory with an instruction file that is not yet loaded. Returns
    /// `None` when there is nothing new, including for a path outside the
    /// root. Instruction files that exist but cannot be loaded, in the
    /// directories searched, are reported in a snapshot's `skipped` list
    /// unless `loaded` already reports them, so a snapshot may list skipped
    /// files and no loaded ones. The cap applies to the new snapshot on its
    /// own.
    ///
    /// # Errors
    ///
    /// Returns an error if the working directory or `path` cannot be
    /// resolved.
    pub fn load_closest(
        &self,
        path: &Path,
        loaded: &InstructionSnapshot,
    ) -> Result<Option<InstructionSnapshot>, LoadError> {
        let loaded_paths = loaded.resolved_paths();
        let plan = self.plan()?;
        // Discovery operates on directories and spellings. A new CLAUDE.md
        // alias may expand previously presented AGENTS.md bytes for the first
        // time. Canonical identities deduplicate content only in the reader.
        let mut searched_dirs = HashSet::new();
        loop {
            let mut discovery =
                plan.closest_ordered(path, &self.import_settings, &searched_dirs)?;
            discovery.skipped.retain(|s| !loaded.skipped.contains(s));
            let next_dir = discovery.matched_dir.take();
            if loaded.skipped.is_empty() {
                discovery.roots.retain(|candidate| {
                    !loaded
                        .files
                        .iter()
                        .any(|f| f.scope == candidate.scope && f.path == candidate.path)
                });
            }
            let mut snapshot = crate::imports::read(
                &plan,
                discovery,
                &self.import_settings,
                self.harness_homes.home.as_deref(),
                loaded_paths.clone(),
                self.cap_bytes,
            );
            let previous = snapshot.skipped.len();
            snapshot.skipped.retain(|s| !loaded.skipped.contains(s));
            if snapshot.skipped.len() != previous {
                snapshot.digest = snapshot.compute_digest();
            }
            if !snapshot.files.is_empty() || !snapshot.skipped.is_empty() {
                return Ok(Some(snapshot));
            }
            if !next_dir.is_some_and(|dir| searched_dirs.insert(dir)) {
                return Ok(None);
            }
        }
    }
}

/// The BLAKE3 digest of `bytes`, as an [`InstructionFile`] records it.
#[must_use]
pub fn digest_bytes(bytes: &[u8]) -> Blake3Digest {
    Blake3Digest::of(bytes)
}

/// The snapshot digest of these fields. See the module docs.
fn snapshot_digest(
    cap_bytes: ByteSize,
    files: &[InstructionFile],
    skipped: &[SkippedFile],
    text: &str,
) -> Blake3Digest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(SNAPSHOT_DIGEST_DOMAIN);
    put_u64(&mut hasher, cap_bytes.get());
    put_count(&mut hasher, files.len());
    for file in files {
        put_path(&mut hasher, &file.path);
        put_scope(&mut hasher, file.scope);
        put_str(&mut hasher, &file.digest.to_prefixed());
        put_u64(&mut hasher, file.size);
        put_u64(&mut hasher, file.included_bytes);
        hasher.update(&[u8::from(file.truncated)]);
    }
    put_count(&mut hasher, skipped.len());
    for skipped in skipped {
        put_path(&mut hasher, &skipped.path);
        put_scope(&mut hasher, skipped.scope);
        put_str(&mut hasher, &skipped.reason);
    }
    put_str(&mut hasher, text);
    hasher.finalize().into()
}

fn put_u64(hasher: &mut blake3::Hasher, value: u64) {
    hasher.update(&value.to_le_bytes());
}

/// Puts a number of records, which is not a [`ByteSize`].
fn put_count(hasher: &mut blake3::Hasher, count: usize) {
    // `usize` is at most 64 bits wide on every target Rust supports.
    put_u64(hasher, u64::try_from(count).unwrap_or(u64::MAX));
}

fn put_str(hasher: &mut blake3::Hasher, value: &str) {
    put_u64(hasher, ByteSize::from_len(value.len()).get());
    hasher.update(value.as_bytes());
}

fn put_path(hasher: &mut blake3::Hasher, path: &Path) {
    put_str(hasher, &path.to_string_lossy());
}

fn put_scope(hasher: &mut blake3::Hasher, scope: InstructionScope) {
    put_str(hasher, scope.as_str());
}
