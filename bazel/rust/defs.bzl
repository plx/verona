"""Maps one Cargo package to Bazel targets.

`verona_crate` follows Cargo's own target discovery, so a new module, fixture
or integration test needs no BUILD edit, and Cargo.toml stays the only place
that lists dependencies and features:

| Cargo                        | Bazel                              |
| ---------------------------- | ---------------------------------- |
| `src/lib.rs`                 | `:<package>` and `:unit_tests`     |
| `src/main.rs` of a `[[bin]]` | `:<bin>` and `:<bin>_unit_tests`   |
| `tests/<name>.rs`            | `:<name>_test`                     |
| `tests/<name>/main.rs`       | `:<name>_test`                     |
| examples in doc comments     | `:doc_tests`                       |
| `examples/<name>.rs`         | `:<name>_example`                  |
"""

load("@rules_rs//rs:rust_binary.bzl", "rust_binary")
load("@rules_rs//rs:rust_library.bzl", "rust_library")
load("@rules_rs//rs:rust_proc_macro.bzl", "rust_proc_macro")
load("@rules_rs//rs:rust_test.bzl", "rust_test")
load("@rules_rust//rust:defs.bzl", "rust_doc", "rust_doc_test")
load(":configured.bzl", "rerun_test", "third_party")

# `[workspace.package]` in Cargo.toml. //bazel/tests:manifest_test checks both.
VERSION = "0.1.0"
RUST_VERSION = "1.98"

# Third-party procedural macros that a workspace member names directly.
PROC_MACROS = ["async-trait"]

# Rust modules that several integration tests of one crate share.
_SHARED_TEST_DIRS = ["common", "fixtures", "spelling", "support"]

def _rustc_env(package):
    return {
        # Relative to the execution root at compile time and to the runfiles
        # root at run time. The default is an absolute sandbox path, which is
        # gone when the test runs.
        "CARGO_MANIFEST_DIR": package,
        # Clippy reads the supported Rust version from here.
        "CARGO_PKG_RUST_VERSION": RUST_VERSION,
        "INSTA_WORKSPACE_ROOT": ".",
    }

# The hermetic linker driver warns that it ignores a flag of its own toolchain.
_LINKED = ["-Alinker_messages"]

_PROFILE = select({
    "//bazel/rust:without_debug_assertions": ["-Cdebug-assertions=off"],
    "//conditions:default": [],
})

def _check_cfg(features):
    """Lets rustc report a feature or cfg name that nothing declares, as Cargo does."""
    names = ", ".join(['"{}"'.format(f) for f in sorted(features)])
    return ["--check-cfg=cfg(docsrs,test)", "--check-cfg=cfg(feature, values({}))".format(names)]

def _is_proc_macro(label):
    return any([label.startswith("@crates//{}-".format(name)) for name in PROC_MACROS])

def _deps(name, cargo, kind, dev_only_deps):
    """Splits a crate's dependencies so that variants share third-party builds."""
    declared = cargo["deps"] if kind == "normal" else [d for d in cargo["dev_deps"] if d not in cargo["deps"]]
    crates = [d for d in declared if d.startswith("@crates//") and not _is_proc_macro(d)]
    optional = [d for d in crates if _matches(d, dev_only_deps)]
    by_platform = cargo["deps_by_platform" if kind == "normal" else "dev_deps_by_platform"]
    group = "{}_{}_third_party".format(name, kind)
    third_party(
        name = group,
        deps = [d for d in crates if d not in optional] +
               _with_dev_features(optional) +
               (select(by_platform | {"//conditions:default": []}) if by_platform else []),
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )
    members = [d for d in declared if d.startswith("//")]
    member_optional = [d for d in members if _matches(d, dev_only_deps)]
    return (
        [d for d in members if d not in member_optional] +
        _with_dev_features(member_optional) +
        [d for d in declared if _is_proc_macro(d)] +
        [":" + group]
    )

def _matches(label, names):
    name = label.rsplit("/", 1)[1]
    return any([name == n or name.startswith(n + "-") and name[len(n) + 1].isdigit() for n in names])

def _with_dev_features(values):
    if not values:
        return []
    return select({
        "//bazel/rust:with_dev_features": values,
        "//conditions:default": [],
    })

def _features(cargo, dev_only, disclosure):
    features = [f for f in cargo["crate_features"] if f not in dev_only] + _with_dev_features(dev_only)
    if disclosure:
        features += select({
            "//bazel/rust:with_dev_disclosure": ["dev-disclosure"],
            "//conditions:default": [],
        })
    return features

def verona_crate(
        name,
        cargo,
        proc_macro = False,
        dev_only_features = [],
        dev_only_deps = [],
        disclosure = False,
        variants = {},
        srcs = [],
        compile_data = [],
        test_data = [],
        test_compile_data = [],
        test_deps = [],
        test_env = {},
        test_tags = [],
        unit_test = {},
        tests = {},
        extra_tests = {},
        bins = {},
        benches = {},
        visibility = ["//visibility:public"]):
    """Declares the library, binaries and tests of one Cargo package.

    Args:
      name: the Cargo package name, which is also the directory name.
      cargo: `crate_data()` from `@crates//<package>:data.bzl`.
      proc_macro: the library is a procedural macro.
      dev_only_features: features that only `[dev-dependencies]` turn on.
      dev_only_deps: optional dependencies that only those features use.
      disclosure: the crate has the `dev-disclosure` feature.
      variants: name to a `variant()`, for a set of features that the
        workspace build never compiles. Each gets its own library and tests.
      srcs: modules outside `src/` that the library or binary declares.
      compile_data: files outside `src/` that library code includes.
      test_data: files that the tests open when they run.
      test_compile_data: files that test code includes.
      test_deps: Bazel-only dependencies of every test.
      test_env: environment of every test.
      test_tags: tags of every test.
      unit_test: overrides for `:unit_tests`, such as `size` or `tags`.
      tests: overrides by integration test name. `None` skips the test.
      extra_tests: `[[test]]` tables whose path is outside `tests/`.
      bins: `[[bin]]` name to the overrides of its unit tests.
      benches: `[[bench]]` name to its root. `bazel run -c opt` measures it.
      visibility: of the library and the binaries.
    """
    has_lib = bool(native.glob(["src/lib.rs"], allow_empty = True))

    # What the conventions and layout tests read.
    native.filegroup(
        name = "sources",
        srcs = native.glob(["**"]),
        visibility = ["//visibility:public"],
    )

    # proc-macro-crate reads the manifest of the crate that calls the macro.
    src_data = native.glob(["src/**"], exclude = ["src/**/*.rs"], allow_empty = True)
    fixtures = native.glob(["tests/**"], exclude = ["tests/**/*.rs"], allow_empty = True)

    # Proptest finds a saved seed through the source file that it belongs to.
    seeds = native.glob(["proptest-regressions/**"], allow_empty = True)
    if seeds:
        seeds += native.glob(["src/**/*.rs"])

    known_features = cargo["crate_features"] + dev_only_features + (["dev-disclosure"] if disclosure else [])
    for spec in variants.values():
        known_features = known_features + spec.features

    crate = struct(
        name = name,
        cargo = cargo,
        check_cfg = _check_cfg(_unique(known_features)),
        srcs = native.glob(["src/**/*.rs"]) + srcs,
        compile_data = ["Cargo.toml"] + compile_data,
        src_data = src_data,
        test_compile_data = fixtures + test_compile_data,
        test_deps = test_deps,
        test = {
            "data": fixtures + test_data,
            "env": test_env,
            "tags": test_tags,
        },
        unit_data = fixtures + test_data + src_data + seeds,
        unit_test = unit_test,
        tests = _integration_tests(tests) | extra_tests,
        visibility = visibility,
    )
    features = _features(cargo, dev_only_features, disclosure)
    normal = _deps(name, cargo, "normal", dev_only_deps)
    dev = normal + _deps(name, cargo, "dev", []) + test_deps
    libs = [":" + name] if has_lib else []
    if has_lib:
        _library(crate, "", features, normal, dev, proc_macro)
        rust_doc(
            name = "docs",
            crate = ":" + name,
            crate_features = features,
            rustdoc_flags = ["-Dwarnings"],
            tags = ["any-host"],
            visibility = visibility,
        )
        _doc_tests(crate, "", features)
    for bin, overrides in bins.items():
        _binary(crate, bin, features, normal + libs, dev + libs, overrides)
    _tests(crate, "", features, dev + libs, [":" + b for b in bins])
    programs = {
        f[len("examples/"):-len(".rs")] + "_example": f
        for f in native.glob(["examples/*.rs"], allow_empty = True)
    } | {bench + "_bench": root for bench, root in benches.items()}
    for program, root in programs.items():
        rust_binary(
            name = program,
            testonly = True,
            srcs = native.glob([root.rpartition("/")[0] + "/*.rs"]),
            compile_data = crate.compile_data,
            crate_root = root,
            deps = dev + libs,
            edition = cargo["edition"],
            rustc_env = _rustc_env(native.package_name()),
            rustc_flags = crate.check_cfg + _LINKED + _PROFILE,
            **_common(crate, features),
        )

    for suffix, spec in variants.items():
        # The hub resolves one set of features, so name the difference here.
        own = [d for d in cargo["deps"] if not _matches(d, spec.without)]
        own = [spec.replace.get(d, d) for d in own] + spec.deps
        extra = own + [d for d in cargo["dev_deps"] if d not in own] + test_deps
        _library(crate, "_" + suffix, spec.features, own, extra, proc_macro)
        if spec.doctest:
            _doc_tests(crate, "_" + suffix, spec.features)
        _tests(crate, "_" + suffix, spec.features, extra + [":{}_{}".format(name, suffix)], [], spec.skip_tests)

def variant(features, without = [], deps = [], replace = {}, skip_tests = [], doctest = False):
    """A library with an explicit set of features. See `variants`.

    Args:
      features: every feature that is on.
      without: optional dependencies that these features leave out.
      deps: optional dependencies that the workspace build leaves out.
      replace: dependencies to swap for variants of their own.
      skip_tests: integration tests that need a feature which is off.
      doctest: whether to run the documentation examples against it.

    Returns:
      The value for `variants`.
    """
    return struct(
        features = features,
        without = without,
        deps = deps,
        replace = replace,
        skip_tests = skip_tests,
        doctest = doctest,
    )

def _common(crate, features):
    return {
        "crate_features": features,
        "lint_config": crate.cargo.get("lint_config"),
        "version": VERSION,
    }

def _library(crate, suffix, features, deps, test_deps, proc_macro):
    rule = rust_proc_macro if proc_macro else rust_library
    rule(
        name = crate.name + suffix,
        srcs = crate.srcs,
        compile_data = crate.compile_data + crate.src_data,
        crate_name = crate.cargo["crate_name"],
        deps = deps,
        edition = crate.cargo["edition"],
        rustc_env = _rustc_env(native.package_name()),
        rustc_flags = crate.check_cfg + _PROFILE + (_LINKED if proc_macro else []),
        visibility = crate.visibility,
        **_common(crate, features),
    )
    _test(
        crate,
        name = "unit_tests" + suffix,
        crate = ":" + crate.name + suffix,
        deps = test_deps,
        compile_data = crate.test_compile_data,
        overrides = crate.unit_test,
        **(_common(crate, features) | crate.test | {"data": crate.unit_data}),
    )

def _doc_tests(crate, suffix, features):
    rust_doc_test(
        name = "doc_tests" + suffix,
        size = "medium",
        crate = ":" + crate.name + suffix,
        crate_features = features,
        # The rule rejects the group that `third_party` makes. It takes the
        # crate's own dependencies from the crate.
        deps = crate.cargo["dev_deps"] + crate.test_deps,
    )

def _binary(crate, bin, features, deps, test_deps, overrides):
    rust_binary(
        name = bin,
        srcs = crate.srcs,
        compile_data = crate.compile_data + crate.src_data,
        crate_root = "src/main.rs",
        deps = deps,
        edition = crate.cargo["edition"],
        rustc_env = _rustc_env(native.package_name()),
        rustc_flags = crate.check_cfg + _LINKED + _PROFILE,
        visibility = crate.visibility,
        **_common(crate, features),
    )
    _test(
        crate,
        name = bin + "_unit_tests",
        crate = ":" + bin,
        deps = test_deps,
        compile_data = crate.test_compile_data,
        overrides = overrides,
        **(_common(crate, features) | crate.test | {"data": crate.unit_data}),
    )
    rust_doc(
        name = bin + "_docs",
        crate = ":" + bin,
        crate_features = features,
        rustdoc_flags = [
            "-Dwarnings",
            # As `cargo doc` does for a binary.
            "--document-private-items",
            "-Arustdoc::private_intra_doc_links",
        ],
        tags = ["any-host"],
        visibility = crate.visibility,
    )

def _integration_tests(tests):
    """Finds the roots that Cargo would, with the overrides of each."""
    roots = {
        f[len("tests/"):-len(".rs")]: f
        for f in native.glob(["tests/*.rs"], allow_empty = True)
    } | {
        f.split("/")[1]: f
        for f in native.glob(["tests/*/main.rs"], allow_empty = True)
    }
    for name in tests:
        if name not in roots:
            fail("tests names {}, which is not in tests/".format(name))
    return {
        test: tests.get(test, {}) | {"root": root}
        for test, root in roots.items()
        if tests.get(test, {}) != None
    }

def _tests(crate, suffix, features, deps, bins, skip = []):
    shared = native.glob(
        ["tests/{}/**/*.rs".format(d) for d in _SHARED_TEST_DIRS],
        allow_empty = True,
    )
    for test, overrides in crate.tests.items():
        if test in skip:
            continue
        overrides = dict(overrides)
        root = overrides.pop("root")
        srcs = [root] + shared + overrides.pop("srcs", []) + native.glob(
            ["tests/{}/**/*.rs".format(test)],
            allow_empty = True,
        )
        _test(
            crate,
            name = test + "_test" + suffix,
            srcs = _unique(srcs),
            crate_name = test.replace("-", "_"),
            crate_root = root,
            compile_data = crate.compile_data + crate.test_compile_data,
            deps = deps,
            edition = crate.cargo["edition"],
            overrides = overrides,
            rustc_env = _rustc_env(native.package_name()) | {
                # An absolute directory that every sandbox can write to.
                "CARGO_TARGET_TMPDIR": "/tmp",
            },
            **(_common(crate, features) | crate.test | {"data": crate.test["data"] + bins}),
        )

def _unique(labels):
    return {label: None for label in labels}.keys()

def _test(crate_info, name, overrides, data, compile_data, deps, env, tags, **kwargs):
    overrides = dict(overrides)
    copy = overrides.pop("copy", [])
    size = overrides.pop("size", "medium")
    paths = overrides.pop("paths", {})
    if copy or paths:
        # See `copy` and `paths` in configured.bzl.
        rerun_test(
            name = name,
            size = size,
            copy = copy,
            paths = paths,
            tags = tags + overrides.get("tags", []),
            test = name + "_binary",
        )
        name += "_binary"
        tags = tags + ["manual"]
    rust_test(
        name = name,
        size = size,
        compile_data = _unique(compile_data + overrides.pop("compile_data", [])),
        data = _unique(data + overrides.pop("data", [])),
        deps = deps + overrides.pop("deps", []),
        rustc_flags = crate_info.check_cfg + _LINKED + _PROFILE,
        env = {
            # A check must never rewrite its own snapshots.
            "INSTA_UPDATE": "no",
            "RUST_BACKTRACE": "1",
        } | env | overrides.pop("env", {}),
        tags = tags + overrides.pop("tags", []),
        **(kwargs | overrides),
    )
