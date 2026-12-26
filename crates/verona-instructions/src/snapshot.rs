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
//! The text of a file goes through [`FileGate::clean`] before the cap counts
//! and cuts it.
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

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use verona_types::{AbsolutePath, Blake3Digest, ByteSize};

use crate::discover::{
    Candidate, DiscoverError, Discovery, InstructionScope, SearchPlan, SkippedFile,
};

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
    /// The files, imports and entries of `external_imports` that could not be
    /// used.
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
    /// Each entry is a discovered file and its raw bytes. `gate` cleans the
    /// text.
    #[must_use]
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    pub fn assemble(
        contents: Vec<(Candidate, Vec<u8>)>,
        skipped: Vec<SkippedFile>,
        cap_bytes: u64,
        gate: &dyn FileGate,
    ) -> Self {
        let mut files = Vec::with_capacity(contents.len());
        let mut sections = Vec::new();
        let cap_bytes = ByteSize::new(cap_bytes);
        let mut remaining = cap_bytes;
        let mut requested: u64 = 0;
        let mut included_total: u64 = 0;

        for (candidate, bytes) in contents {
            let decoded = String::from_utf8_lossy(&bytes);
            let decoded = gate.clean(&decoded);
            let full_len = ByteSize::from_len(decoded.len()).get();
            requested = requested.saturating_add(full_len);
            let take = decoded.floor_char_boundary(remaining.to_usize().unwrap_or(usize::MAX));
            let included = &decoded[..take];
            let included_bytes = ByteSize::from_len(included.len()).get();
            remaining = ByteSize::new(remaining.get() - included_bytes);
            included_total += included_bytes;
            let truncated = included_bytes < full_len;

            if !included.is_empty() {
                let header = format!(
                    "<!-- source: {} ({}) -->",
                    candidate.path.display(),
                    candidate.scope.as_str(),
                );
                let mut section = format!("{}\n{included}", gate.clean(&header));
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
        self.files.iter().map(|file| resolved(&file.path)).collect()
    }
}

/// Where `path` leads now, or `path` itself when it cannot be resolved.
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// One load of a session: where it looked, and what it loaded.
///
/// A session keeps the load at its start and each later one whose text is
/// still in its context, and gives them to [`InstructionLoader::load_reached`],
/// which then loads nothing twice. The record can be stored and read back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionLoad {
    /// The project root at the time. A session that goes on in another
    /// checkout has another one, and knows its files by their place below it.
    pub root: PathBuf,
    /// The working directory for the load at the start. For a later one, the
    /// closest directory to the reached path that had something new.
    pub directory: PathBuf,
    /// The instruction file names that the load followed, in load order. One
    /// of them can be another name for a file that was loaded before. A name
    /// that was skipped is not here, so a later load tries it again.
    pub names: Vec<PathBuf>,
    /// What the load produced.
    pub snapshot: InstructionSnapshot,
}

/// Decides about each file that an [`InstructionLoader`] finds.
///
/// Most of the files come from a checkout, which nobody has to have looked at,
/// so a file can lead to anything on the disk. A closure that takes the file is
/// a gate too.
pub trait FileGate {
    /// Whether to load `file`, which is an instruction file or an import.
    ///
    /// The loader asks before it opens the file and acts on the answer
    /// alone. It neither shows a skipped file nor follows its imports. Text
    /// that is loaded already can get another name without a question.
    fn verdict(&self, file: &Candidate) -> Verdict;

    /// Whether `entry` may allow the file that it leads to. It is one of the
    /// `external_imports` of the host, with `~` expanded.
    ///
    /// The loader reports an entry that is skipped, and the entry then allows
    /// nothing. The reason completes a sentence that ends in "because". An entry
    /// that may allow its file decides nothing about it: the loader still asks
    /// for a [`verdict`](Self::verdict). By default every entry may.
    fn entry_verdict(&self, _entry: &AbsolutePath) -> Verdict {
        Verdict::Load
    }

    /// The text of a file that loads, without what must not leave the host,
    /// such as a known credential.
    ///
    /// The loader asks for the whole text, before the cap cuts it, because a
    /// part of a credential could not be recognized. By default the text stays
    /// as it is.
    fn clean<'a>(&self, text: &'a str) -> Cow<'a, str> {
        Cow::Borrowed(text)
    }
}

impl<F: Fn(&Candidate) -> Verdict> FileGate for F {
    fn verdict(&self, file: &Candidate) -> Verdict {
        self(file)
    }
}

/// The answer of a [`FileGate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Load the file, or let the entry allow it.
    Load,
    /// Leave the file or the entry out, and report it as a [`SkippedFile`].
    Skip {
        /// Why, for a person to read.
        reason: String,
    },
}

/// What a session has from its earlier loads, with every path below the
/// project root as it is spelled in this checkout.
#[derive(Default)]
struct Known {
    names: HashSet<PathBuf>,
    files: HashSet<PathBuf>,
    skipped: Vec<SkippedFile>,
}

impl Known {
    fn of(loads: &[InstructionLoad], root: &Path) -> Self {
        let mut known = Self::default();
        for load in loads {
            let here = |path: &Path| {
                path.strip_prefix(&load.root)
                    .map_or_else(|_| path.to_path_buf(), |below| root.join(below))
            };
            let snapshot = &load.snapshot;
            known.names.extend(load.names.iter().map(|name| here(name)));
            let files = snapshot
                .files
                .iter()
                .map(|file| resolved(&here(&file.path)));
            known.files.extend(files);
            let skipped = snapshot.skipped.iter().map(|file| SkippedFile {
                path: here(&file.path),
                ..file.clone()
            });
            known.skipped.extend(skipped);
        }
        known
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
/// use verona_instructions::{Candidate, InstructionLoader, InstructionScope, Verdict};
///
/// // The engine's own gate asks what the `read` tool may read.
/// let gate = |file: &Candidate| match file.scope {
///     InstructionScope::User => Verdict::Load,
///     InstructionScope::Project => Verdict::Skip { reason: "not reviewed".into() },
/// };
/// let snapshot = InstructionLoader::new("/work/repo/crate")
///     .with_user_dir("/home/me/.config/verona")
///     .load_at_start(&gate)?
///     .snapshot;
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
    /// The home directory in `homes` is also where a leading `~` points, in an
    /// `@` import and in `external_imports`; without one, such imports and
    /// entries are skipped.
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
    /// As for [`plan`](Self::plan).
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
    /// Returns an error if the working directory cannot be resolved, or the
    /// search for the git root fails at a directory.
    pub fn plan(&self) -> Result<SearchPlan, LoadError> {
        Ok(SearchPlan::new(
            &self.cwd,
            self.root.as_deref(),
            self.user_dir.as_deref(),
        )?)
    }

    /// Discovers and reads the instruction files for the working directory,
    /// with the record that a session keeps for its later loads. `gate`
    /// decides about each file before it is opened.
    ///
    /// A file that the gate skips or that cannot be read is recorded in
    /// [`InstructionSnapshot::skipped`] rather than failing the load.
    ///
    /// # Errors
    ///
    /// As for [`plan`](Self::plan).
    pub fn load_at_start(&self, gate: &dyn FileGate) -> Result<InstructionLoad, LoadError> {
        let plan = self.plan()?;
        let discovery = plan.discover(&self.import_settings, &self.harness_homes, gate);
        let (names, snapshot) = self.read(&plan, discovery, HashSet::new(), gate);
        Ok(InstructionLoad {
            directory: plan.cwd.clone(),
            names,
            snapshot,
            root: plan.root,
        })
    }

    /// Reads the files of `discovery`. Also returns the names that it
    /// followed, which are the [`names`](InstructionLoad::names) of the load.
    fn read(
        &self,
        plan: &SearchPlan,
        discovery: Discovery,
        loaded: HashSet<PathBuf>,
        gate: &dyn FileGate,
    ) -> (Vec<PathBuf>, InstructionSnapshot) {
        let roots = discovery.roots.iter().map(|file| file.path.clone());
        let mut names: Vec<_> = roots.collect();
        let home = self.harness_homes.home.as_deref();
        let external = self.import_settings.external_files(home, gate);
        let unusable = external.unusable.clone();
        let snapshot = crate::imports::read(
            plan,
            discovery,
            external,
            home,
            loaded,
            self.cap_bytes,
            gate,
        );
        // A file that was loaded can be among the skipped ones too, when an
        // import leads back to it. An entry of `external_imports` is no file
        // that the load skipped, even if it has the same path.
        names.retain(|name| {
            let mut skipped = snapshot.skipped.iter();
            snapshot.files.iter().any(|file| file.path == *name)
                || !skipped.any(|file| file.path == *name && !unusable.contains(file))
        });
        (names, snapshot)
    }

    /// The files outside the project that the host lets an instruction file
    /// lead to, as the host names them, with `~` expanded. Without a home
    /// directory, an entry that starts with `~` names no file and is left out.
    /// The others need not lead to a file. A load reports each entry that allows
    /// nothing as skipped.
    pub fn external_imports(&self) -> impl Iterator<Item = AbsolutePath> {
        let home = self.harness_homes.home.as_deref();
        self.import_settings.listed(home)
    }

    /// Loads the instruction files that apply to `path`, a file or directory
    /// that a session reached after its start, and that it does not have yet.
    ///
    /// Searches each directory from the project root down to `path`, so the
    /// outermost new file comes first. `loads` are the session's earlier
    /// loads. A file that one of them has is not loaded again, whatever has
    /// become of it. An instruction file that one of them skipped is tried
    /// again, and reported again only for another reason. `gate` decides about
    /// each new file before it is opened. The cap applies to this load on its
    /// own and works as it does at the start.
    ///
    /// Returns `None` when there is nothing new, including for a path outside
    /// the root. A load can hold skipped files and no loaded ones.
    ///
    /// # Errors
    ///
    /// As for [`plan`](Self::plan), and if `path` cannot be resolved.
    pub fn load_reached(
        &self,
        path: &Path,
        loads: &[InstructionLoad],
        gate: &dyn FileGate,
    ) -> Result<Option<InstructionLoad>, LoadError> {
        let plan = self.plan()?;
        let dirs = plan.dirs_for(path)?;
        let known = Known::of(loads, &plan.root);
        let mut discovery = Discovery::in_dirs(&dirs, &self.import_settings, gate);
        // Go by the names and not by the files behind them. A new CLAUDE.md
        // can be a link to an AGENTS.md that was loaded without its imports.
        discovery
            .roots
            .retain(|file| !known.names.contains(&file.path));
        let (names, mut snapshot) = self.read(&plan, discovery, known.files, gate);
        let found = snapshot.skipped.len();
        snapshot
            .skipped
            .retain(|file| !known.skipped.contains(file));
        if snapshot.skipped.len() != found {
            snapshot.digest = snapshot.compute_digest();
        }
        if snapshot.files.is_empty() && snapshot.skipped.is_empty() {
            return Ok(None);
        }
        let new = || {
            names
                .iter()
                .chain(snapshot.skipped.iter().map(|file| &file.path))
        };
        let directory = dirs
            .into_iter()
            .rfind(|dir| new().any(|path| path.starts_with(dir)))
            .unwrap_or_else(|| plan.root.clone());
        Ok(Some(InstructionLoad {
            root: plan.root,
            directory,
            names,
            snapshot,
        }))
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
