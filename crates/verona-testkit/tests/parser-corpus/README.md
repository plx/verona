# Parser fuzzing

`cargo test -p verona-testkit --test parser_fuzz --locked` runs all five parser targets with generated inputs on the workspace toolchain.

For coverage-guided runs, install the pinned runner and toolchain, then launch the same targets from the repository root.

```sh
rustup toolchain install nightly-2026-12-09 --profile minimal
cargo install cargo-bolero --version 0.13.5 --locked --no-default-features --features libfuzzer
bash crates/verona-testkit/tests/fuzz-parsers.sh 10s
```

The duration applies to each parser after compilation. Pull requests use ten seconds per parser. The weekly job uses four minutes. Each parser starts with its example from this directory. Repeated local runs retain new corpus entries under `target/parser-fuzz/<parser>/corpus`. A failing run writes its triggering bytes to the adjacent `crashes` directory and CI uploads them.
