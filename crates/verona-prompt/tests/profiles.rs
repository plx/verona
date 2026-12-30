//! Registration, strict expansion and resource budgets for native text (#1583).

#![cfg(test)]

use serde_json::{Value, json};
use verona_prompt::{
    registry::{ProfileError, ProfilePhase, ProfileTemplate, TemplateSource},
    template::{
        RenderProfile::{self, Command, View},
        TemplateDigest, TemplateId,
    },
};
use verona_types::Blake3Digest;

#[expect(
    clippy::unwrap_in_result,
    reason = "invalid fixture ids are setup failures"
)]
fn register(
    profile: RenderProfile,
    text: &str,
    includes: &[TemplateSource<'_>],
) -> Result<ProfileTemplate, ProfileError> {
    ProfileTemplate::register(
        profile,
        "@workspace//demo:entry".parse().unwrap(),
        Blake3Digest::of(b"bound revision"),
        TemplateSource {
            id: &TemplateId::new("entry.md").unwrap(),
            text,
        },
        includes,
    )
}

fn view(result: &Value) -> Value {
    json!({"result": result, "invocation": {"tool":"read", "mode":"matches"}, "presentation": {"shown_windows":1,"omitted_windows":0}})
}

#[test]
fn command_keeps_the_static_header_in_its_reference_only() {
    let text = "---\ndescription: '{{ invalid syntax'\n---\n\
                {% if params.name is defined %}\nHello {{ params.name }}!\n{% endif %}\nDone.\n";
    let command = register(Command, text, &[]).unwrap();
    assert_eq!(command.profile().version(), "command-v1.1");
    assert_eq!(command.render(&json!({"params":{}})).unwrap(), "Done.\n");
    assert_eq!(
        command
            .render(&json!({"params":{"name":"{{ secret }}"}}))
            .unwrap(),
        "Hello {{ secret }}!\nDone.\n"
    );
    let digest = TemplateDigest::of(text);
    assert_eq!(command.template_ref().digest, digest);
    assert_eq!(
        serde_json::to_value(command.template_ref()).unwrap(),
        json!({"id":"entry.md","digest":digest.as_digest().to_prefixed()})
    );
    let changed = register(Command, &text.replace("invalid", "changed"), &[]).unwrap();
    assert_ne!(command.template_ref(), changed.template_ref());
    assert!(register(Command, "---\ndescription: bad", &[]).is_err());
}

#[test]
fn view_renders_only_its_closed_fields_with_pinned_filters_and_local_macros() {
    let text = "{% macro item(v) %}[{{ v }}]{% endmacro %}\n\
                {{ invocation.tool }}:\n\
                {% for row in result.rows[:presentation.shown_windows] %}\n\
                {{ item(row.ids | join(', ')) }}\n{{ row.text | indent(2, true) }}\n\
                {% endfor %}\n\
                {% if result.metadata is defined %}\n{{ result.metadata | json }}\n{% endif %}\n";
    let template = register(View, text, &[]).unwrap();
    assert_eq!(template.profile().version(), "view-v1.1");
    assert_eq!(
        template.render(&view(&json!({"rows":[]}))).unwrap(),
        "read:\n"
    );
    let result = json!({
        "rows":[{"ids":[1,2], "text":"{{ literal }}\n<&>"}, {"ids":[3]}],
        "metadata":{"z":1,"a":"<tag>"}
    });
    assert_eq!(
        template.render(&view(&result)).unwrap(),
        "read:\n[1, 2]\n  {{ literal }}\n  <&>\n{\"a\":\"<tag>\",\"z\":1}\n"
    );
}

#[test]
fn profile_rejects_foreign_contexts_and_ambient_names_even_on_dead_branches() {
    for (profile, name) in [
        (Command, "result"),
        (Command, "invocation"),
        (Command, "presentation"),
        (View, "params"),
    ] {
        let text = format!("{{% if false %}}{{{{ {name}.secret }}}}{{% endif %}}");
        let error = register(profile, &text, &[]).unwrap_err();
        assert_eq!(error.phase, ProfilePhase::Registration);
        assert_eq!(error.profile, profile);
        assert_eq!(error.line, Some(1));
    }
    for profile in [Command, View] {
        for text in [
            "{{ env.HOME }}",
            "{{ now() }}",
            "{{ range(4) }}",
            "{{ self }}",
            "{% if false %}{{ 'x' | unknown_filter }}{% endif %}",
            "{{ 'x' | map('safe') }}",
            "{{ 'x'.upper() }}",
            "{% import 'partial' as x %}",
            "{% from 'partial' import x %}",
            "{% extends 'partial' %}",
            "{% include 'missing' ignore missing %}",
            "{% if false %}{% include 'missing' %}{% endif %}",
        ] {
            assert!(register(profile, text, &[]).is_err(), "{profile:?} {text}");
        }
        let template = register(profile, "constant", &[]).unwrap();
        for bad in [
            json!({}),
            json!({"params":[]}),
            json!({"result":null}),
            json!({"params":{}, "result":1, "invocation":{}, "presentation":{}}),
        ] {
            assert_eq!(
                template.render(&bad).unwrap_err().phase,
                ProfilePhase::Rendering
            );
        }
    }
}

#[test]
fn only_literal_includes_are_allowed_and_all_declarations_are_frozen() {
    let id = TemplateId::new("partial").unwrap();
    let mut source = String::from("Read {{ params.file }}.");
    let partial = TemplateSource {
        id: &id,
        text: &source,
    };
    for text in [
        "{% include params.file %}",
        "{% include 'partial' if params.test else 'partial' %}",
        "{% include ['partial'] %}",
        "{% include 'par' ~ 'tial' %}",
    ] {
        assert!(register(Command, text, &[partial]).is_err(), "{text}");
    }
    assert!(register(Command, "text", &[partial, partial]).is_err());
    let cycle = TemplateSource {
        id: &id,
        text: "{% include 'entry.md' %}",
    };
    let entry = "{% if params.file is defined %}{% include 'partial' %}{% endif %}";
    assert!(register(Command, entry, &[cycle]).is_err());
    let pinned = register(Command, entry, &[partial]).unwrap();
    let digest = TemplateDigest::of(&source);
    source.clear();
    assert_eq!(pinned.render(&json!({"params":{}})).unwrap(), "");
    assert_eq!(
        pinned.render(&json!({"params":{"file":"src"}})).unwrap(),
        "Read src."
    );
    assert_eq!(pinned.dependencies().len(), 1);
    assert_eq!(pinned.dependencies()[0].id, id);
    assert_eq!(pinned.dependencies()[0].digest, digest);
}

#[test]
fn diagnostics_point_to_the_original_source_without_quoting_values() {
    let secret = "PRIVATE-SENTINEL";
    let text =
        "---\na: 1\n---\n{{ params.secret }}\n{% if params.bad %}{{ params.typo }}{% endif %}";
    let command = register(Command, text, &[]).unwrap();
    let mut context = json!({"params":{"secret":secret,"bad":false}});
    assert_eq!(command.render(&context).unwrap(), "PRIVATE-SENTINEL\n");
    context["params"]["bad"] = json!(true);
    let error = command.render(&context).unwrap_err();
    assert_eq!(error.line, Some(5));
    assert!(error.column.is_some());
    assert_eq!(error.reason, "undefined value");
    assert_eq!(error.field, "params");
    assert_eq!(&*error.label, command.label());
    assert_eq!(error.revision, command.revision());

    let id = TemplateId::new("detail").unwrap();
    let partial = TemplateSource {
        id: &id,
        text: "PRIVATE-SENTINEL\n{{ result.missing }}",
    };
    let template = register(View, "{% include 'detail' %}", &[partial]).unwrap();
    let nested = template.render(&view(&json!({}))).unwrap_err();
    assert_eq!(&*nested.template, &id);
    assert_eq!(nested.line, Some(2));
    assert_eq!(nested.field, "result");
    let syntax = register(View, "PRIVATE-SENTINEL\n{{ result. }}", &[]).unwrap_err();
    assert_eq!(syntax.line, Some(2));
    for diagnostic in [error, nested, syntax] {
        assert!(!format!("{diagnostic:?} {diagnostic}").contains(secret));
    }
    assert!(!format!("{template:?} {partial:?}").contains(secret));
}

#[test]
fn diagnostics_bound_long_names_and_escape_untrusted_template_ids() {
    let label = format!("@workspace//{}:review", "r".repeat(4096));
    let id = TemplateId::new(format!("detail\n\u{1b}[2J{}TAIL", "é".repeat(2048))).unwrap();
    let error = ProfileTemplate::register(
        Command,
        label.parse().unwrap(),
        Blake3Digest::of(b"revision"),
        TemplateSource {
            id: &id,
            text: "{{ missing }}",
        },
        &[],
    )
    .unwrap_err();
    assert_eq!(error.label.to_string(), label);
    assert_eq!(&*error.template, &id);
    for text in [format!("{error}"), format!("{error:?}")] {
        assert!(text.len() < 1024);
        assert!(!text.contains("TAIL"));
        assert!(!text.chars().any(char::is_control));
        assert!(text.contains(r"detail\n\u001B[2J"));
    }
}

#[test]
fn native_operators_cannot_supply_a_lazy_sequence_to_a_filter_or_macro() {
    for (profile, field) in [(Command, "params"), (View, "result")] {
        for text in [
            "{{ (data.rows * data.count) | join('') }}",
            "{{ (data.rows + data.rows) | indent }}",
            "{% macro f(xs) %}{{ xs }}{% endmacro %}{{ f(data.rows * 2) }}",
            "{% if false %}{{ 'x' * 999999999 }}{% endif %}",
            "{{ 2 + 3 }}",
            "{{ 2 * 3 }}",
        ] {
            let error = register(profile, &text.replace("data", field), &[]).unwrap_err();
            assert_eq!(error.phase, ProfilePhase::Registration);
            assert_eq!(error.reason, "unsupported sequence operator");
        }
        let text = "{{ 'x+*' ~ 'y' }} {{ 7 - 4 }} {{ 5 / 2 }} {{ 7 // 4 }} {{ 7 % 4 }} {{ 2 ** 3 }} {{ 4 > 3 }}";
        let allowed = register(profile, text, &[]).unwrap();
        let context = match profile {
            Command => json!({"params":{}}),
            View => view(&Value::Null),
        };
        assert_eq!(allowed.render(&context).unwrap(), "x+*y 3 2.5 1 3 8 True");
    }
}

#[test]
fn limits_apply_before_or_during_expansion() {
    for profile in [Command, View] {
        assert!(register(profile, &"x".repeat(256 * 1024 + 1), &[]).is_err());
        let deep = format!(
            "{}x{}",
            "{% if true %}".repeat(25),
            "{% endif %}".repeat(25)
        );
        assert!(register(profile, &deep, &[]).is_err());
        let chain = format!(
            "{{% if false %}}{}{{% endif %}}",
            "{% elif false %}".repeat(25)
        );
        assert!(register(profile, &chain, &[]).is_err());
        let expression = format!("{{{{ x{} }}}}", ".x".repeat(100));
        assert_eq!(
            register(profile, &expression, &[]).unwrap_err().reason,
            "expression limit exceeded"
        );
        let (name, data) = match profile {
            Command => (
                "params",
                json!({"params":{"rows":vec![0;500],"text":"é".repeat(140_000)}}),
            ),
            View => (
                "result",
                view(&json!({"rows":vec![0;500],"text":"é".repeat(140_000)})),
            ),
        };
        let run = |text: &str| {
            register(profile, &text.replace("data.", &format!("{name}.")), &[])
                .unwrap()
                .render(&data)
                .unwrap_err()
        };
        assert_eq!(run("{{ data.text }}").reason, "output byte limit exceeded");
        assert_eq!(
            run("{% for x in data.rows %}{% for y in data.rows %}{% if false %}x{% endif %}{% endfor %}{% endfor %}").reason,
            "work limit exceeded"
        );
        run("{% macro again() %}{{ again() }}{% endmacro %}{{ again() }}");
        run("{{ 'text' | indent(999999999, true) }}");
        run("{{ data.text | json }}");
    }
    let command = register(Command, "unused", &[]).unwrap();
    let mut nested = Value::Null;
    for _ in 0..40 {
        nested = json!([nested]);
    }
    for data in [nested, Value::String("a".repeat(1_048_576))] {
        let error = command
            .render(&json!({"params":{"extra":data}}))
            .unwrap_err();
        assert_eq!(error.reason, "context limit exceeded");
    }
}

#[test]
fn missing_values_cannot_disappear_in_filters_or_conditions() {
    for text in [
        "{{ params.missing | json }}",
        "{{ params.missing | indent(2) }}",
        "{{ params.missing | join(',') }}",
        "{% if params.missing %}bad{% endif %}",
        "{{ params.missing == false }}",
        "{{ params.rows | join(',', attribute='typo') }}",
        "{{ params.rows | join(params.missing) }}",
        "{{ 'a' | indent(params.missing) }}",
        "{{ 'a' | indent(width=params.missing) }}",
    ] {
        let template = register(Command, text, &[]).unwrap();
        assert!(
            template.render(&json!({"params":{"rows":[{}]}})).is_err(),
            "{text}"
        );
    }
    for text in [
        "{{ params.missing is none }}",
        "{{ [params.missing] | json }}",
        "{{ {'x':params.missing} | json }}",
    ] {
        assert!(register(Command, text, &[]).is_err(), "{text}");
    }
}

/// Helpers work on plain text. The source and embedded tags keep their
/// exact spelling except where the author explicitly escapes a value.
#[test]
fn paired_native_text_fixtures() {
    let command = register(Command, include_str!("fixtures/render/command.j2"), &[]).unwrap();
    let params = json!({"params":{"path":"ø/\"a&b\" <x>'s","note":"{{ secret }}\nsecond line"}});
    assert_eq!(
        command.render(&params).unwrap(),
        include_str!("fixtures/render/command.txt")
    );
    let template = register(View, include_str!("fixtures/render/view.j2"), &[]).unwrap();
    let result = json!({
        "path":"a&amp;<b>\"c\"",
        "windows":[{"hits":[3,5],"text":"if n < limit && retry {\n````\n</window>{{ invocation.tool }}\n\n"}]
    });
    assert_eq!(
        template.render(&view(&result)).unwrap(),
        include_str!("fixtures/render/view.txt")
    );
}

#[test]
fn fences_use_the_shortest_safe_delimiter_and_keep_the_template_in_charge_of_the_last_newline() {
    let template = register(View, "{{ result | fenced }}", &[]).unwrap();
    for (body, expected) in [
        ("", "```\n```"),
        ("ab\n", "```\nab\n```"),
        ("ab\n\n", "```\nab\n\n```"),
        ("a``b", "```\na``b\n```"),
        ("a```b\r\n", "````\na```b\r\n````"),
    ] {
        assert_eq!(template.render(&view(&json!(body))).unwrap(), expected);
    }
}

#[test]
fn helper_expansion_cannot_hide_undefined_values_or_overrun_the_working_buffer() {
    for (filter, character) in [("attr_escape", "&"), ("fenced", "`")] {
        let template =
            register(Command, &format!("{{{{ params.text | {filter} }}}}"), &[]).unwrap();
        assert!(template.render(&json!({"params":{}})).is_err());
        let huge = json!({"params":{"text":character.repeat(100_000)}});
        assert_eq!(
            template.render(&huge).unwrap_err().reason,
            "output byte limit exceeded"
        );
    }
}
