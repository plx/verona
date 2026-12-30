"""Checks which features reach a binary, crate by crate (#1075)."""

load("@rules_rust//rust:defs.bzl", "rust_common")
load(":configured.bzl", "VARIANT_ATTRS", "variant")

_EDGES = ["binary", "crate", "deps", "proc_macro_deps"]

_FeaturesInfo = provider(
    doc = "The features of every crate below a target.",
    fields = {"crates": "depset of (label, comma-separated features)"},
)

def _collect_impl(target, ctx):
    below = []
    for name in _EDGES:
        for dep in _as_list(getattr(ctx.rule.attr, name, None)):
            if _FeaturesInfo not in dep:
                continue

            # rules_rust lists every dependency here, configured as a tool,
            # and then uses only the macros.
            if name == "proc_macro_deps" and not _is_proc_macro(dep):
                continue
            below.append(dep[_FeaturesInfo].crates)
    own = []
    if hasattr(ctx.rule.attr, "crate_features"):
        own.append((str(target.label), ",".join(ctx.rule.attr.crate_features)))
    return [_FeaturesInfo(crates = depset(own, transitive = below))]

def _is_proc_macro(dep):
    return rust_common.crate_info in dep and dep[rust_common.crate_info].type == "proc-macro"

def _as_list(value):
    if value == None:
        return []
    return value if type(value) == "list" else [value]

_collect = aspect(
    implementation = _collect_impl,
    attr_aspects = _EDGES,
)

def _feature_audit_test_impl(ctx):
    problems = []
    seen = {}
    for label, joined in ctx.attr.binary[0][_FeaturesInfo].crates.to_list():
        features = joined.split(",")
        package = label.split("//")[-1].partition(":")[0].rpartition("/")[2]
        for crate, forbidden in ctx.attr.forbidden.items():
            first_party = label.startswith("@@//") or label.startswith("//")
            name = package if first_party else label.partition("//:")[2]
            if crate != name and not (crate == "*" and first_party):
                continue
            seen[crate] = True
            for feature in forbidden:
                if feature in features:
                    problems.append("{} has {}".format(label, feature))
        for crate in ctx.attr.required:
            if crate == package:
                seen[crate] = True
    for crate in ctx.attr.forbidden.keys() + ctx.attr.required:
        if crate not in seen:
            problems.append("no crate named {} is below {}".format(crate, ctx.attr.binary[0].label))
    failed = bool(problems)
    if failed != ctx.attr.is_control:
        problems.append("expected {}".format("a finding" if ctx.attr.is_control else "no finding"))
    out = ctx.actions.declare_file(ctx.label.name)
    ok = failed == ctx.attr.is_control
    ctx.actions.write(out, "#!/bin/sh\ncat <<'END'\n{}\nEND\nexit {}\n".format("\n".join(problems), 0 if ok else 1), is_executable = True)
    return [DefaultInfo(executable = out)]

feature_audit_test = rule(
    implementation = _feature_audit_test_impl,
    doc = """Fails when a forbidden feature reaches a crate below a binary.

    `*` stands for every first-party crate. A crate that is missing fails too,
    since the rule would otherwise check nothing after a rename.""",
    attrs = VARIANT_ATTRS | {
        "binary": attr.label(aspects = [_collect], cfg = variant, mandatory = True),
        "is_control": attr.bool(doc = "For a control that shows the audit can fail."),
        "forbidden": attr.string_list_dict(mandatory = True),
        "required": attr.string_list(),
    },
    test = True,
)
