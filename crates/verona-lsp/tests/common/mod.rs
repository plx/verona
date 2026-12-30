//! Helpers shared by the LSP integration tests.

use lsp_types::request::Request;
use serde_json::Value;

/// The scripted peer's `test/probe` request (see `tests/server.py`), which
/// the tests send to read the peer's recorded state or to steer it.
pub(crate) enum Probe {}

impl Request for Probe {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = "test/probe";
}
