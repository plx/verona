//! AGENTS.md and CLAUDE.md loading.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.
//!
//! [`InstructionLoader`] finds the instruction files that apply to a working
//! directory (see [`discover`] for the order), reads them under a size cap,
//! and returns an [`InstructionSnapshot`] recording each file's path,
//! digest, size and truncation, plus the concatenated text with provenance
//! headers. `verona` does this when a session starts.
//! [`InstructionLoader::load_reached`] loads the files that apply to a path
//! which the session reaches later. `verona-core` calls it after a file tool
//! has used the path.

pub mod discover;
pub mod imports;
pub mod layouts;
pub mod snapshot;

pub use discover::{
    AGENTS_MD, CLAUDE_MD, Candidate, DiscoverError, Discovery, INSTRUCTION_FILE_NAMES,
    InstructionScope, SearchPlan, SkippedFile, find_git_root,
};
pub use snapshot::{
    DEFAULT_CAP_BYTES, FileGate, InstructionFile, InstructionLoad, InstructionLoader,
    InstructionSnapshot, LoadError, Truncation, Verdict, digest_bytes,
};
