//! Headless core engine for the Verona coding-agent harness.
//!
//! This crate is a placeholder. The domain model is still being designed, so
//! nothing here should be treated as a stable API yet.

/// The version of this crate, as recorded in `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_set() {
        assert!(!VERSION.is_empty());
    }
}
