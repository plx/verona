//! AGENTS.md and CLAUDE.md loading.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.
//!
//! [`InstructionLoader`] finds the instruction files that apply to a working
//! directory (see [`discover`] for the order), reads them under a size cap,
//! and returns an [`InstructionSnapshot`] recording each file's path,
//! digest, size and truncation, plus the concatenated text with provenance
//! headers. [`InstructionLoader::load_closest`] loads the closest files for
//! a path touched later in the session.

pub mod discover;
pub mod imports;
pub mod layouts;
pub mod snapshot;

pub use discover::{
    AGENTS_MD, CLAUDE_MD, Candidate, DiscoverError, Discovery, INSTRUCTION_FILE_NAMES,
    InstructionScope, SearchPlan, SkippedFile, find_git_root,
};
pub use snapshot::{
    DEFAULT_CAP_BYTES, InstructionFile, InstructionLoader, InstructionSnapshot, LoadError,
    Truncation, digest_bytes,
};
