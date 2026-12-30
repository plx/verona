"""Exercise the workspace's resolved logging bans offline (#1067, #1075).

Run with Python 3.8+ after fetching the locked dependencies. R9 checks
handwritten uses of the primitives needed by checked macro expansions.
"""

import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CARGO = os.environ.get("CARGO", "cargo")
SOURCE = """\
use vl::warn as permitted;

macro_rules! guarded {
    ($value:expr) => { vl::info!("checked"; count = $value) };
}

pub fn checked(n: u64) {
    let root = vl::span!(parent: None, INFO, "request"; count = n);
    let (work, fields) = vl::span!(parent: &root, DEBUG, "work"; count: u64);
    fields.count.record(&n);
    work.in_scope(|| permitted!("count {n}", n));
    vl::event!(INFO, "checked"; count = n);
    vl::log!(INFO, "plain {n}", n);
    guarded!(n);
}

#[cfg(feature = "blocked")]
extern crate tr as tracing;

#[cfg(feature = "blocked")]
#[tr::instrument(skip_all)] //~ macro
pub fn blocked(n: u64, span: &tr::Span, values: &tr::field::ValueSet<'_>,
               logger: &dyn legacy::Log, record: &legacy::Record<'_>) {
    use legacy::error as alarm;
    use tr::warn_span as start;
    let _ = tr::trace_span!("raw"); //~ macro
    let _ = start!("renamed"); //~ macro
    let _ = tr::error_span!("raw"); //~ macro
    tr::record_all!(span, count = n); //~ macro method
    legacy::trace!("raw"); //~ macro
    legacy::warn!("raw"); //~ macro
    vl::info!("checked"; count = { alarm!("nested"); n }); //~ macro
    guarded!({ legacy::info!("wrapper"); n }); //~ macro
    let _ = vl::span!(INFO, "checked"; count = { legacy::debug!("nested"); n }); //~ macro
    #[expect(clippy::disallowed_methods, reason = "one synthetic raw write")]
    span.record("count", n);
    guarded!({ span.record("count", n); n }); //~ method
    span.record_all(values); //~ method
    logger.log(record); //~ method
    let _ = legacy::Record::builder(); //~ method
    let mut builder = legacy::RecordBuilder::new(); //~ method
    builder.args(format_args!("raw")); //~ method
    let _ = builder.build(); //~ method
    #[expect(clippy::disallowed_methods, reason = "obsolete exception")] //~ unused
    checked(n);
}

#[cfg(feature = "blocked")]
pub fn reexports(dispatch: &tr::Dispatch, subscriber: &dyn tr::Subscriber,
                 id: &tr::span::Id, record: &tr::span::Record<'_>, event: &tr::Event<'_>) {
    dispatch.record(id, record); //~ method
    dispatch.event(event); //~ method
    subscriber.record(id, record); //~ method
}
"""


def consumer(root):
    metadata = json.loads(
        subprocess.check_output(
            [
                CARGO,
                "metadata",
                "--offline",
                "--locked",
                "--no-deps",
                "--format-version=1",
            ],
            cwd=ROOT,
        )
    )
    facade = next(p for p in metadata["packages"] if p["name"] == "verona-log")
    versions = {d["name"]: d["req"] for d in facade["dependencies"]}
    path = json.dumps(str(Path(facade["manifest_path"]).parent), ensure_ascii=False)
    (root / "Cargo.toml").write_text(
        f"""
[workspace]
[package]
name = "logging-lint-probe"
version = "0.0.0"
edition = "2024"
[lib]
path = "probe.rs"
[dependencies]
vl = {{ package = "verona-log", path = {path} }}
tr = {{ package = "tracing", version = "{versions["tracing"]}" }}
legacy = {{ package = "log", version = "{versions["log"]}" }}
[features]
blocked = []
stale = []
""",
        encoding="utf-8",
    )
    (root / "probe.rs").write_text(SOURCE, encoding="utf-8")
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    args = ["--offline", "--manifest-path", root / "Cargo.toml", "--target-dir", metadata["target_directory"]]
    # Prune only the scratch lock and prove all rejected examples are valid Rust.
    subprocess.run([CARGO, "check", *args, "--quiet", "--features", "blocked"], cwd=ROOT, check=True)
    return args


def clippy(args, config, feature, expected):
    cmd = [CARGO, "clippy", *args, "--locked", "--no-deps", "--message-format=json"]
    if feature:
        cmd.extend(["--features", feature])
    run = subprocess.run(
        [*cmd, "--", "-D", "warnings"],
        cwd=ROOT,
        text=True,
        env=dict(os.environ, CLIPPY_CONF_DIR=str(config)),
        capture_output=True,
        check=False,
    )
    found = set()
    diagnostics = []
    for line in run.stdout.splitlines():
        item = json.loads(line)
        if item["reason"] != "compiler-message":
            continue
        msg = item["message"]
        diagnostics.append(msg["rendered"] or msg["message"])
        code = (msg["code"] or {}).get("code")
        primary = [s for s in msg["spans"] if s["is_primary"]]
        if not primary and msg["level"] in ("warning", "error"):
            found.add(("<no location>", 0, msg["level"], code))
        for span in primary:
            # Native macros can report the same ban on both their
            # invocation and expansion. Require the same caller line.
            while span["expansion"]:
                span = span["expansion"]["span"]
            found.add((Path(span["file_name"]).name, span["line_start"], msg["level"], code))
    if found != expected or (run.returncode != 0) != (feature == "blocked"):
        missing = []
        for file, n, level, code in sorted(expected - found):
            text = SOURCE if file == "probe.rs" else (config / file).read_text(encoding="utf-8")
            line = text.splitlines()[n - 1].strip()
            missing.append(f"{file}:{n}: missing {code or level} for {line}\n")
        raise SystemExit(
            f"Unexpected Clippy result for {feature or 'protected'} (exit {run.returncode}).\n"
            + "".join(missing + diagnostics)
            + run.stderr
        )


def exercise(root):
    args = consumer(root)
    codes = {
        "macro": "clippy::disallowed_macros",
        "method": "clippy::disallowed_methods",
        "unused": "unfulfilled_lint_expectations",
    }
    blocked = {
        ("probe.rs", n, "error", codes[marker])
        for n, line in enumerate(SOURCE.splitlines(), 1)
        for marker in line.partition("//~")[2].split()
    }
    clippy(args, ROOT, None, set())
    clippy(args, ROOT, "blocked", blocked)
    # Unresolved paths warn on clippy.toml even under -D warnings. Use a
    # distinct Cargo feature so the probe runs again with the bad config.
    (root / "clippy.toml").write_text(
        'disallowed-macros = ["tracing::stale_1075"]\ndisallowed-methods = ["tracing::Span::stale_1075"]\n',
        encoding="utf-8",
    )
    clippy(args, root, "stale", {("clippy.toml", n, "warning", None) for n in (1, 2)})


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
    print("Logging Clippy fixtures passed.")
