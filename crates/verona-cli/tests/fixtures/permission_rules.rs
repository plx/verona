//! Identical offline matcher inputs for doctor and config validate (#1011).

/// A user rule, an untrusted project rule and any expected validation detail.
pub(super) const CASES: [(&str, &str, Option<&str>); 6] = [
    (
        "[[permissions.rules]]\neffect='deny'\ntool={glob='mcp__{a-private-sentinel'}",
        "",
        Some("invalid glob"),
    ),
    (
        r#"
[[permissions.rules]]
effect = "ask"
tool = { name = "read" }
examples.matches = [{ tool = "write", args = {} }]
"#,
        "",
        Some("failed examples.matches[0]"),
    ),
    // A misspelled `args` must not leave a rule that allows every command.
    (
        "[[permissions.rules]]\neffect='allow'\ntool={name='shell'}\narg=[{command='a-private-sentinel'}]",
        "",
        Some("rule 0 of the user rules: unknown field `arg`"),
    ),
    // Both callers set HOME to the parent of the directory passed with -C.
    // Only the right combination of working directory and home matches.
    (
        r#"
[[permissions.rules]]
effect = "deny"
tool = { name = "read" }
args = [{ path = { anchor = "home", glob = "notes/**" } }]
examples.matches = [{ tool = "read", path_args = ["path"], args = { path = "../notes/one" } }]
"#,
        "",
        None,
    ),
    (
        "",
        "[[permissions.rules]]\neffect='allow'\ntool={glob='mcp__{a-private-sentinel'}",
        None,
    ),
    (
        "",
        "[[permissions.rules]]\neffect='deny'\ntool={glob='mcp__{a-private-sentinel'}",
        Some("invalid glob"),
    ),
];
