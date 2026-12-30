# Parser fuzzing

`bazel test //crates/verona-testkit/...` runs all five parser tests on the workspace toolchain. Bazel runs each test in a separate executable. The `//crates/verona-testkit:parser_fuzz_sse_test` line, for example, identifies the SSE parser even if the process exits before reporting a result. To run just that test, name that target. Add `--nocache_test_results` to try new inputs after a pass.

For coverage-guided runs, install the pinned runner and toolchain, then launch the same targets from the repository root.

```sh
rustup toolchain install nightly-2026-12-09 --profile minimal
cargo install cargo-bolero --version 0.13.5 --locked --no-default-features --features libfuzzer
bash crates/verona-testkit/tests/fuzz-parsers.sh 10s
```

The duration applies to each parser after compilation. Pull requests use ten seconds per parser. The weekly job uses four minutes. Each parser starts with its example from this directory. Repeated local runs retain new corpus entries under `target/parser-fuzz/<parser>/corpus`. A failing run writes its triggering bytes to the adjacent `crashes` directory and CI uploads them.
