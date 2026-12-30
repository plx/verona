"""Builds the same first-party crates with other features or optimization.

Three flags choose how first-party crates are compiled:

- `dev_features` is on by default, as in `cargo test --workspace`, where
  `[dev-dependencies]` turn on `test-support` and the like. A shipped binary
  turns it off.
- `dev_disclosure` is off by default. It turns on the feature of the same name.
- `debug_assertions` is on by default. Without it, code that tests
  `cfg(debug_assertions)` is compiled as in a release, but as fast as ever.

Third-party crates never depend on these flags, so `third_party` resets them on
the way. A variant then rebuilds only first-party crates.
"""

load("@bazel_skylib//lib:shell.bzl", "shell")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_rust//rust:defs.bzl", "rust_clippy_aspect", "rust_common", "rustfmt_aspect")

_DEV_FEATURES = "//bazel/rust:dev_features"
_DEV_DISCLOSURE = "//bazel/rust:dev_disclosure"
_DEBUG_ASSERTIONS = "//bazel/rust:debug_assertions"
_MODE = "//command_line_option:compilation_mode"

def _reset_impl(_settings, _attr):
    return {_DEBUG_ASSERTIONS: True, _DEV_DISCLOSURE: False, _DEV_FEATURES: True}

_reset = transition(
    implementation = _reset_impl,
    inputs = [],
    outputs = [_DEBUG_ASSERTIONS, _DEV_DISCLOSURE, _DEV_FEATURES],
)

def _third_party_impl(ctx):
    infos = []
    runfiles = ctx.runfiles()
    for dep in ctx.attr.deps:
        crate = dep[rust_common.crate_info]
        if crate.type == "proc-macro":
            fail("{} is a procedural macro. Add it to PROC_MACROS in bazel/rust/defs.bzl.".format(dep.label))
        infos.append(rust_common.dep_variant_info(
            crate_info = crate,
            dep_info = dep[rust_common.dep_info],
            build_info = None,
            cc_info = dep[CcInfo] if CcInfo in dep else None,
            crate_group_info = None,
        ))
        runfiles = runfiles.merge(dep[DefaultInfo].default_runfiles)
    return [
        rust_common.crate_group_info(dep_variant_infos = depset(infos)),
        DefaultInfo(runfiles = runfiles),
    ]

third_party = rule(
    implementation = _third_party_impl,
    doc = "The third-party dependencies of a crate, in the same configuration for every variant.",
    attrs = {
        "deps": attr.label_list(
            cfg = _reset,
            providers = [rust_common.crate_info],
        ),
    },
)

def _variant_impl(settings, attr):
    return {
        _DEBUG_ASSERTIONS: attr.debug_assertions,
        _DEV_DISCLOSURE: attr.dev_disclosure,
        _DEV_FEATURES: attr.dev_features,
        _MODE: attr.compilation_mode or settings[_MODE],
    }

variant = transition(
    implementation = _variant_impl,
    inputs = [_MODE],
    outputs = [_DEBUG_ASSERTIONS, _DEV_DISCLOSURE, _DEV_FEATURES, _MODE],
)

VARIANT_ATTRS = {
    "compilation_mode": attr.string(
        doc = "`fastbuild`, `dbg` or `opt`. The default keeps the caller's.",
        values = ["", "dbg", "fastbuild", "opt"],
    ),
    "debug_assertions": attr.bool(default = True),
    "dev_disclosure": attr.bool(default = False),
    "dev_features": attr.bool(default = True),
}

def _variant_binary_impl(ctx):
    binary = ctx.attr.binary[0] if type(ctx.attr.binary) == "list" else ctx.attr.binary
    out = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = out, target_file = ctx.executable.binary, is_executable = True)
    return [DefaultInfo(
        executable = out,
        files = depset([out]),
        runfiles = ctx.runfiles([out]).merge(binary[DefaultInfo].default_runfiles),
    )]

variant_binary = rule(
    implementation = _variant_binary_impl,
    doc = "A binary built with other features or optimization.",
    attrs = VARIANT_ATTRS | {
        "binary": attr.label(cfg = variant, executable = True, mandatory = True),
    },
    executable = True,
)

def _variant_clippy_impl(ctx):
    checks = [
        dep[OutputGroupInfo].clippy_checks
        for dep in ctx.attr.deps
        if OutputGroupInfo in dep and hasattr(dep[OutputGroupInfo], "clippy_checks")
    ]
    if not checks:
        fail("no target in deps has a crate for Clippy")
    files = depset(transitive = checks)
    return [DefaultInfo(files = files), OutputGroupInfo(clippy_checks = files)]

variant_clippy = rule(
    implementation = _variant_clippy_impl,
    doc = "Runs Clippy on crates built with other features. A finding fails the build.",
    attrs = VARIANT_ATTRS | {
        "deps": attr.label_list(aspects = [rust_clippy_aspect], cfg = variant, mandatory = True),
    },
)

# A filter that matches nothing makes libtest pass, so a renamed test would
# silently stop running. List the selection first.
_RUN = """\
#!/usr/bin/env bash
set -euo pipefail
{exports}
if [[ "$("{test}" "$@" --list --format terse)" != *": test"* ]]; then
    echo "No test of {label} matches: $*" >&2
    exit 1
fi
{enter}
exec "$OLDPWD/{test}" "$@"
"""

# Bazel lays out a test's files as symbolic links. A test of the files
# themselves, such as one that resolves links or refuses them, gets copies.
_COPY = """\
mkdir "$TEST_TMPDIR/files"
cp -RL {files} "$TEST_TMPDIR/files/"
cd "$TEST_TMPDIR/files"
"""

def _rerun_test_impl(ctx):
    test = ctx.attr.test[0] if type(ctx.attr.test) == "list" else ctx.attr.test
    exports = []
    runfiles = ctx.runfiles(ctx.files.data, transitive_files = depset())
    for target, name in ctx.attr.paths.items():
        files = target[DefaultInfo].files.to_list()
        program = target[DefaultInfo].files_to_run.executable
        if not program and len(files) != 1:
            fail("{} must be a program or one file".format(target.label))
        exports.append('export {}="$PWD/{}"'.format(name, (program or files[0]).short_path))
        runfiles = runfiles.merge(ctx.runfiles(files)).merge(target[DefaultInfo].default_runfiles)
    for target in ctx.attr.path_tools:
        exports.append('export PATH="$PWD/{}:$PATH"'.format(target[DefaultInfo].files_to_run.executable.short_path.rpartition("/")[0]))
        runfiles = runfiles.merge(ctx.runfiles(target[DefaultInfo].files.to_list()))
    for target in ctx.attr.data + ctx.attr.path_tools:
        runfiles = runfiles.merge(target[DefaultInfo].default_runfiles)
    for name, value in ctx.attr.env.items():
        exports.append("export {}={}".format(name, shell.quote(value)))
    out = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(out, _RUN.format(
        enter = _COPY.format(files = " ".join([shell.quote(f) for f in ctx.attr.copy])) if ctx.attr.copy else "cd .",
        exports = "\n".join(exports),
        label = test.label,
        test = ctx.executable.test.short_path,
    ), is_executable = True)
    inherited = test[RunEnvironmentInfo]
    lints = test[OutputGroupInfo]
    return [
        # The lint configurations visit this target and not the test in it.
        OutputGroupInfo(
            clippy_checks = getattr(lints, "clippy_checks", depset()),
            rustfmt_checks = getattr(lints, "rustfmt_checks", depset()),
        ),
        DefaultInfo(
            executable = out,
            runfiles = runfiles.merge(ctx.runfiles([ctx.executable.test])).merge(test[DefaultInfo].default_runfiles),
        ),
        RunEnvironmentInfo(
            environment = inherited.environment,
            inherited_environment = inherited.inherited_environment + ctx.attr.env_inherit,
        ),
    ]

rerun_test = rule(
    implementation = _rerun_test_impl,
    doc = """Runs an existing `rust_test` again with other arguments or features.

    It suits `#[ignore]` tests that need a worker or a service: the test binary
    is compiled once and shared with the ordinary run.""",
    attrs = VARIANT_ATTRS | {
        "copy": attr.string_list(
            doc = "Files and directories in the runfiles to copy, following links. The test starts beside the copies.",
        ),
        "data": attr.label_list(allow_files = True),
        "env": attr.string_dict(),
        "env_inherit": attr.string_list(),
        "path_tools": attr.label_list(
            doc = "Programs that the test finds on `PATH`, such as a language server.",
            allow_files = True,
            cfg = "target",
        ),
        "paths": attr.label_keyed_string_dict(
            doc = "A program or file to the variable that receives its absolute path.",
            allow_files = True,
        ),
        "test": attr.label(
            aspects = [rust_clippy_aspect, rustfmt_aspect],
            cfg = variant,
            executable = True,
            mandatory = True,
        ),
    },
    test = True,
)
