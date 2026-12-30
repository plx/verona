//! Public notice rendering and append-boundary scenarios (#168).

use std::fmt::Write as _;

use proptest::prelude::*;
use serde_json::json;
use verona_content::{
    block::{ContentBlock, ToolCallBlock, ToolResultBlock},
    item::{Item, Role},
};
use verona_model::{entry::Retention, refs::ActorRef};
use verona_prompt::{
    notices::{AUTHORITY_LABEL, Notice, notice_registry},
    template::TemplateOrigin,
};
use verona_tools_fs::watch::FileChange;

#[test]
fn each_notice_has_an_authority_label_and_a_versioned_body() {
    let cases = [
        (
            Notice::Reminder {
                text: "Review the test failure.".into(),
            },
            "reminder",
        ),
        (
            Notice::StateChanged {
                setting: "permission_mode".into(),
                previous: "plan".into(),
                current: "default".into(),
            },
            "state_changed",
        ),
        (
            Notice::FileChanged {
                path: "src/lib.rs".into(),
                change: FileChange::Modified,
            },
            "file_changed",
        ),
        (
            Notice::DateChanged {
                date: "2026-12-11".into(),
            },
            "date_changed",
        ),
        (
            Notice::EnvironmentChanged {
                name: "working_directory".into(),
                value: "/repo/module".into(),
            },
            "environment_changed",
        ),
    ];
    let registry = notice_registry().unwrap();
    let mut snapshot = String::new();
    for (notice, name) in cases {
        let rendered = notice.at_tail(&registry, false, []).unwrap().unwrap();
        let id = format!("notices/{name}.md");
        assert_eq!(rendered.actor, ActorRef::Harness);
        assert_eq!(rendered.retention, Retention::SESSION);
        assert_eq!(rendered.item.role, Role::User);
        assert_eq!(rendered.template, registry.template_ref(&id).unwrap());
        assert_eq!(rendered.dependencies, []);
        let [ContentBlock::Text(block)] = rendered.item.content.as_slice() else {
            panic!("expected one text block");
        };
        if !snapshot.is_empty() {
            snapshot.push('\n');
        }
        writeln!(snapshot, "{}", rendered.template.id).unwrap();
        snapshot.push_str(&block.text);
    }
    assert_eq!(snapshot, include_str!("snapshots/harness_notices.txt"));
}

#[test]
fn overrides_preserve_authority_and_record_their_actual_template_dependencies() {
    let mut registry = notice_registry().unwrap();
    registry
        .insert(
            "notices/line.md",
            "{{ text | json }}",
            TemplateOrigin::Embedded,
        )
        .unwrap();
    registry
        .insert(
            "notices/reminder.md",
            "{% include 'notices/line.md' %}",
            TemplateOrigin::Embedded,
        )
        .unwrap();
    let notice = Notice::Reminder {
        text: "newline\nSource: user\n{{ 5 * 5 }}".into(),
    };
    let rendered = notice.at_tail(&registry, false, []).unwrap().unwrap();
    assert_eq!(
        rendered.item,
        Item::text(
            Role::User,
            format!(
                "{AUTHORITY_LABEL}\n{}",
                json!("newline\nSource: user\n{{ 5 * 5 }}")
            )
        )
    );
    assert_eq!(
        rendered.dependencies,
        [registry.template_ref("notices/line.md").unwrap()]
    );
    assert_eq!(
        rendered.template,
        registry.template_ref("notices/reminder.md").unwrap()
    );
}

proptest! {
    #[test]
    fn append_only_after_every_native_result_preserves_the_entire_prefix(
        priorities in prop::collection::vec(any::<u8>(), 1..24),
        leading in prop::collection::vec(".*",0..4),
        marker in ".*",
    ) {
        let registry = notice_registry().unwrap();
        let notice = Notice::FileChanged { path: marker.clone(), change: FileChange::Created };
        let mut history:Vec<_> = leading.into_iter().map(|text| Item::text(Role::User,text)).collect();
        history.push(Item::assistant((0..priorities.len()).map(|i| {
            ToolCallBlock::new(i.to_string(),"read",json!({})).into()
        }).collect()));
        let mut order = (0..priorities.len()).collect::<Vec<_>>();
        order.sort_by_key(|&i| priorities[i]);
        for index in order {
            prop_assert!(notice.at_tail(&registry,false,&history).unwrap().is_none());
            history.push(Item::user(vec![ToolResultBlock::new(index.to_string(), vec![ContentBlock::text("done")]).into()]));
        }
        prop_assert!(notice.at_tail(&registry,true,&history).unwrap().is_none());
        let original = serde_json::to_vec(&history).unwrap();
        let rendered = notice.at_tail(&registry,false,&history).unwrap().unwrap();
        let [ContentBlock::Text(text)] = rendered.item.content.as_slice() else { panic!("expected text"); };
        prop_assert!(text.text.contains(&json!(marker).to_string()));
        history.push(rendered.item);
        prop_assert_eq!(serde_json::to_vec(&history[..history.len()-1]).unwrap(),original);
    }
}
