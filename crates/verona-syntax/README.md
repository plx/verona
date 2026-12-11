# Source outlines

`verona_syntax::outline::Outline::parse` analyzes a Rust or Python file in memory. The outline lists declarations in source order, including nested functions and methods. Each declaration has a half-open UTF-8 byte range, a name range and an optional parent index. The symbol map retains every declaration with the same spelling. On incomplete files, `has_errors()` reports parser recovery and the outline includes declarations the grammar recovered.

`chunks` covers every byte of the file. It groups adjacent syntax nodes up to a requested size, subdividing larger nodes at child boundaries. An indivisible token, string, comment or stretch of trivia can exceed that size.

The `rust`, `python` and `bash` features select individual grammars. All three are enabled by default. Bash supports the separate shell-command parser. For example, a caller that only needs Python outlines can depend on `verona-syntax` with `default-features = false, features = ["python"]`.

Run the example from the workspace root to print a fixture’s declaration ranges.

```sh
cargo run --locked -p verona-syntax --example outline -- rust crates/verona-syntax/tests/fixtures/outline.rs
```

## Linked size

The stripped release outline example measured as follows on Apple Silicon macOS with rustc 1.100.1. Each build used the same example, compiler, release profile and lockfile. The example accepts the language at runtime, so every enabled outline grammar is linked into the executable.

| Enabled grammars | Executable bytes |
| --- | ---: |
| None | 360,096 |
| Python | 908,848 |
| Rust | 1,585,936 |
| Python and Rust | 2,031,936 |

To reproduce, run the following for each feature set, using an empty string for the baseline.

```sh
CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked -p verona-syntax --example outline --no-default-features --features rust,python
wc -c < target/release/examples/outline
```
