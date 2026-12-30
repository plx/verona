#!/usr/bin/env bash
# One Clippy policy for just, hk and both CI hosts (#1075).
set -euo pipefail

# A stale lock must fail here, before a local check can refresh it and
# accidentally let later frozen builds pass. Preserve explicit Cargo flags.
case " $* " in
    *" --locked "*|*" --frozen "*) ;;
    *) set -- --locked "$@" ;;
esac

log=$(mktemp)
trap 'rm -f "$log"' EXIT
if [[ -t 1 ]]; then export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-always}"; fi

cargo clippy --workspace --all-targets "$@" -- -D warnings 2>&1 | tee "$log"
# --all-targets turns on the features that dev-dependencies enable, such as
# test-support. Lint the binary without them, so that code that only a test
# helper uses is found (#1437). This lints its workspace dependencies too.
cargo clippy -p verona-cli "$@" -- -D warnings 2>&1 | tee -a "$log"
cargo clippy -p verona-provider-cloud --all-features --all-targets "$@" -- -D warnings 2>&1 | tee -a "$log"
cargo clippy --workspace --all-features --all-targets "$@" -- -D warnings 2>&1 | tee -a "$log"
# A stale ban in clippy.toml only warns, even under -D warnings.
if grep -qF 'does not refer to a' "$log"; then
    echo 'error: a clippy.toml path no longer resolves. Correct the path and check its fixture.' >&2
    exit 1
fi

# Feature subsets can omit reqwest::blocking. The full builds above
# check those paths. The offline consumer checks the logging bans.
bash .github/scripts/clippy-feature-subsets.sh
python3 -B .github/scripts/test-logging-lints.py
