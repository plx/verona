//! Static command metadata and admission policy (#1595).

#![cfg(test)]

use serde_json::json;
use verona_commands::command::typed::{
    CommandCaller::{Model, User},
    CommandPlacement::{Prompt, Scope},
    ManualRequest, TypedCommand, TypedCommandError,
};
use verona_types::Blake3Digest;

#[expect(
    clippy::unwrap_in_result,
    reason = "an invalid fixture label is a setup failure"
)]
fn parse(header: &str) -> Result<TypedCommand, TypedCommandError> {
    let label = "@workspace//review:command".parse().unwrap();
    let source = format!(
        "---\ndescription: 'PRIVATE {{% invalid'\nparameters: ':inputs'\n{header}\n---\nInspect {{{{ params.path }}}}.\n"
    );
    TypedCommand::parse(label, source.as_bytes())
}

#[test]
fn only_declared_command_text_renders_once() {
    let header = r#"caller: user
placement: scope
goal: |-
  ---
  Review {{ params.path }}
result_contract: ":findings"
manuals: [":help", {manual: ":detail", section: selection}]
tool_grants: [scope_finish]"#;
    let definition = parse(header).unwrap();
    assert_eq!(definition.description(), "PRIVATE {% invalid");
    assert!(!format!("{definition:?}").contains("PRIVATE"));
    assert!(matches!(
        definition.manuals(),
        [ManualRequest::Whole(_), ManualRequest::Section { .. }]
    ));
    assert_eq!(definition.tool_grants()[0].as_str(), "scope_finish");
    definition.authorize(User, Scope).unwrap();
    assert!(definition.authorize(Model, Scope).is_err());
    assert!(definition.authorize(User, Prompt).is_err());
    let (prompt, goal) = definition.templates(Blake3Digest::of(b"frozen")).unwrap();
    let context = json!({"params":{"path":"{{ secret }}"}});
    assert_eq!(prompt.render(&context).unwrap(), "Inspect {{ secret }}.\n");
    assert_eq!(
        goal.unwrap().render(&context).unwrap(),
        "---\nReview {{ secret }}"
    );
    assert_eq!(
        prompt.template_ref().digest.as_digest(),
        &Blake3Digest::of(definition.source().as_bytes())
    );
}

#[test]
fn a_plain_prompt_carries_no_scope_requests() {
    let header = "caller: user\nplacement: prompt";
    let definition = parse(header).unwrap();
    definition.authorize(User, Prompt).unwrap();
    assert!(definition.authorize(Model, Prompt).is_err());
    assert!(definition.authorize(User, Scope).is_err());
    for field in [
        "goal: Go",
        "role: reviewer",
        "manuals: [':manual']",
        "tool_grants: [read]",
        "result_contract: ':outcome'",
    ] {
        let error = parse(&format!("{header}\n{field}")).unwrap_err();
        assert!(matches!(error, TypedCommandError::PromptRequirements));
    }
}

#[test]
fn unsupported_caller_placement_and_headers_fail_closed() {
    for header in [
        "caller: model\nplacement: prompt",
        "caller: user\nplacement: child",
        "caller: user\nplacement: side",
        "caller: user\nplacement: scope",
        "caller: user\nplacement: scope\nresult_contract: ':out'\nmanuals: [{manual: ':guide', section: read, arguments: {path: PRIVATE}}]",
        "caller: user\nplacement: prompt\ncaller: user",
        "caller: user\nplacement: prompt\nunknown: PRIVATE",
        "placement: prompt",
        "caller: user",
    ] {
        let error = parse(header).unwrap_err();
        assert!(!format!("{error} {error:?}").contains("PRIVATE"));
    }
}

#[test]
fn repeated_manual_sections_count_towards_the_per_command_limit() {
    let header = |count| {
        format!(
            "caller: user\nplacement: scope\nresult_contract: ':out'\nmanuals: [{}]",
            vec!["':guide'"; count].join(",")
        )
    };
    assert_eq!(parse(&header(512)).unwrap().manuals().len(), 512);
    assert!(matches!(
        parse(&header(513)),
        Err(TypedCommandError::ManualLimit)
    ));
}
