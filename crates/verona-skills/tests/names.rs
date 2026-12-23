//! A skill name from the model is normalized and checked before any lookup,
//! and stored names read back unchanged (#775).

#![cfg(test)]

use std::{collections::BTreeMap, sync::Arc};

use serde_json::json;
use verona_model::{
    entry::{CapabilityAction, ContextEntry, EntryBase, EntryBody, Retention},
    id::{IdGen, ObjectRef, SystemIdGen},
    refs::EventRef,
    tree::EntryTree,
};
use verona_skills::{
    load::{Activation, LoadSkill, ResourceUriError, parse_resource_uri, resource_uri},
    scope::{ScopedSkill, ScopedSkillError},
    skill::{SkillName, SkillNameError},
    snapshot::{Available, Inclusion, Snapshot},
};
use verona_tools::{
    context::{ToolContext, test_operation_id},
    result::ToolError,
    tool::Tool,
};

fn name(text: &str) -> SkillName {
    SkillName::new(text).expect("valid skill name")
}

fn available(text: &str) -> Available {
    Available {
        name: name(text),
        description: format!("Package {text}."),
        path: format!("/skills/{text}/SKILL.md").into(),
        package_root: format!("/skills/{text}").into(),
        boundary: "/skills".into(),
        manual_ref: ObjectRef::of(text.as_bytes()),
        inclusion: Inclusion::Listed,
    }
}

fn catalog() -> Snapshot {
    Snapshot {
        max_listing_bytes: 1024,
        available: vec![available("café"), available("guide")],
    }
}

/// Spellings that differ from a stored name only by normalization form: a
/// decomposed accent (NFD) and full-width compatibility characters.
const EQUIVALENT: [(&str, &str); 3] = [
    ("cafe\u{301}", "café"),
    ("\u{ff47}\u{ff55}\u{ff49}\u{ff44}\u{ff45}", "guide"),
    ("ｃａｆｅ\u{301}", "café"),
];

#[test]
fn equivalent_spellings_build_the_stored_name() {
    for (sent, stored) in EQUIVALENT {
        assert_eq!(name(sent), name(stored), "{sent:?}");
        assert_eq!(name(sent).as_str(), stored);
        assert_eq!(sent.parse::<SkillName>(), Ok(name(stored)));
        assert_eq!(SkillName::try_from(sent.to_owned()), Ok(name(stored)));
    }
}

#[test]
fn each_rule_rejects_the_normalized_text() {
    let cases = [
        ("", SkillNameError::Length),
        (&*"a".repeat(65), SkillNameError::Length),
        ("-guide", SkillNameError::Hyphens),
        ("guide-", SkillNameError::Hyphens),
        ("two--parts", SkillNameError::Hyphens),
        ("Guide", SkillNameError::Characters),
        ("under_score", SkillNameError::Characters),
        ("two words", SkillNameError::Characters),
        ("guide/notes", SkillNameError::Characters),
        // Full-width capitals normalize to ASCII capitals.
        ("\u{ff27}uide", SkillNameError::Characters),
    ];
    for (text, error) in cases {
        assert_eq!(SkillName::new(text), Err(error), "{text:?}");
    }
    assert_eq!(name(&"a".repeat(64)).as_str().len(), 64);
    assert_eq!(name("資料").as_str(), "資料");
}

#[test]
fn json_normalizes_and_checks_on_read_and_writes_a_bare_string() {
    let stored: SkillName = serde_json::from_str(r#""café""#).unwrap();
    assert_eq!(serde_json::to_string(&stored).unwrap(), r#""café""#);
    let sent: SkillName = serde_json::from_str("\"cafe\\u0301\"").unwrap();
    assert_eq!(sent, stored);
    let error = serde_json::from_str::<SkillName>(r#""Café""#).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&SkillNameError::Characters.to_string()),
        "{error}"
    );
}

#[test]
fn a_map_keyed_by_skill_name_is_found_by_normalized_text() {
    let map = BTreeMap::from([(name("café"), 1)]);
    assert_eq!(map.get("café"), Some(&1));
    assert_eq!(map.get(&name("cafe\u{301}")), Some(&1));
}

#[test]
fn lookups_find_a_skill_by_any_equivalent_spelling() {
    let catalog = catalog();
    for (sent, stored) in EQUIVALENT {
        let found = catalog.package(&name(sent)).expect("installed skill");
        assert_eq!(found.name.as_str(), stored);
        assert_eq!(
            catalog.listed(&name(sent)).map(|s| s.manual_ref),
            Some(found.manual_ref)
        );
        let tree = EntryTree::new(SystemIdGen.next_id());
        let scoped =
            ScopedSkill::resolve(&catalog, &tree.root(), &name(sent), SystemIdGen.next_id())
                .expect("a new activation");
        assert_eq!(scoped.skill.name.as_str(), stored);
    }
}

/// The model reads these texts as the enter tool's refusal (#790).
#[test]
fn a_scoped_skill_is_refused_with_its_name_if_it_is_unknown_or_active() {
    let catalog = catalog();
    let mut tree = EntryTree::new(SystemIdGen.next_id());
    let root = tree.root();
    let loaded = ContextEntry {
        base: EntryBase {
            id: SystemIdGen.next_id(),
            epoch_id: tree.epoch_id(),
            parent: None,
            retention: Retention::Region,
            derived_from: vec![],
            defined_by: EventRef {
                session_id: SystemIdGen.next_id(),
                event_id: SystemIdGen.next_id(),
            },
        },
        body: EntryBody::Capability {
            capability_ref: ObjectRef::of("café".as_bytes()),
            action: CapabilityAction::Add,
        },
    };
    let path = tree.extend(&root, vec![loaded]).expect("extend path");
    let refusal =
        |sent| ScopedSkill::resolve(&catalog, &path, &name(sent), SystemIdGen.next_id()).err();
    let active = refusal("cafe\u{301}").expect("the skill is active");
    assert_eq!(active, ScopedSkillError::Active(name("café")));
    assert_eq!(
        active.to_string(),
        r#"Skill "café" is already active outside the proposed scope."#
    );
    let unknown = refusal("other").expect("no such skill");
    assert_eq!(unknown, ScopedSkillError::Unknown(name("other")));
    assert_eq!(
        unknown.to_string(),
        r#"unknown skill "other" in the frozen catalog"#
    );
    assert_eq!(refusal("guide"), None);
}

#[test]
fn skill_uris_round_trip_and_name_their_problem() {
    let guide = name("guide");
    let uri = resource_uri(&guide, "references/data.txt");
    assert_eq!(uri, "skill://guide/references/data.txt");
    assert_eq!(
        parse_resource_uri(&uri),
        Ok(Some((guide.clone(), "references/data.txt")))
    );
    assert_eq!(
        parse_resource_uri("skill://\u{ff47}\u{ff55}\u{ff49}\u{ff44}\u{ff45}/a/b.txt"),
        Ok(Some((guide, "a/b.txt")))
    );
    assert_eq!(parse_resource_uri("src/main.rs"), Ok(None));
    assert_eq!(parse_resource_uri("/skill://guide/x"), Ok(None));
    assert_eq!(
        parse_resource_uri("skill://guide"),
        Err(ResourceUriError::Shape)
    );
    assert_eq!(
        parse_resource_uri("skill://Guide/x"),
        Err(ResourceUriError::Name(SkillNameError::Characters))
    );
    assert_eq!(
        parse_resource_uri("skill:///x"),
        Err(ResourceUriError::Name(SkillNameError::Length))
    );
}

async fn load(sent: &str) -> Result<Activation, ToolError> {
    let tool = LoadSkill::new(Arc::new(catalog()));
    let result = tool
        .call(
            &ToolContext::new(test_operation_id(1)),
            json!({ "name": sent }),
        )
        .await?;
    Ok(serde_json::from_value(result.structured.expect("receipt")).expect("activation"))
}

#[tokio::test]
async fn load_skill_accepts_an_equivalent_spelling_and_records_the_stored_name() {
    for (sent, stored) in EQUIVALENT {
        let activation = load(sent).await.expect("loaded");
        assert_eq!(activation.name.as_str(), stored);
        assert_eq!(activation.manual_ref, ObjectRef::of(stored.as_bytes()));
    }
    let tool = LoadSkill::new(Arc::new(catalog()));
    let result = tool
        .call(
            &ToolContext::new(test_operation_id(1)),
            json!({ "name": "cafe\u{301}" }),
        )
        .await
        .unwrap();
    assert!(
        result
            .joined_text()
            .starts_with("Loaded skill café. Read bundled files with skill://café/relative/path.")
    );
}

#[tokio::test]
async fn load_skill_reports_an_invalid_name_as_an_invalid_argument() {
    assert_eq!(
        load("Guide").await.unwrap_err(),
        ToolError::invalid_arguments(SkillNameError::Characters.to_string())
    );
    assert_eq!(
        load("").await.unwrap_err().to_string(),
        "Invalid arguments: invalid skill name: must contain 1–64 characters"
    );
    assert!(matches!(
        load("missing").await.unwrap_err(),
        ToolError::Failed { .. }
    ));
}

#[test]
fn a_stored_activation_decodes_and_encodes_byte_for_byte() {
    for stored in [
        concat!(
            r#"{"name":"café","#,
            r#""manual_ref":"blake3:63f73d82b0478b296e80573f395df7c1d742df983f745a2bad5c10c9d76137f3","#,
            r#""package_root":"/skills/café"}"#,
        ),
        concat!(
            r#"{"name":"review-notes","#,
            r#""manual_ref":"blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262","#,
            r#""package_root":"/home/user/.verona/skills/review-notes"}"#,
        ),
    ] {
        let activation: Activation = serde_json::from_str(stored).expect("stored activation");
        assert_eq!(serde_json::to_string(&activation).unwrap(), stored);
    }
}

#[test]
fn a_stored_catalog_decodes_and_encodes_byte_for_byte() {
    let stored = concat!(
        r#"{"max_listing_bytes":8192,"available":[{"name":"資料","description":"Package 資料.","#,
        r#""path":"/skills/資料/SKILL.md","package_root":"/skills/資料","boundary":"/skills","#,
        r#""manual_ref":"blake3:63f73d82b0478b296e80573f395df7c1d742df983f745a2bad5c10c9d76137f3","#,
        r#""inclusion":"listed"}]}"#,
    );
    let catalog: Snapshot = serde_json::from_str(stored).expect("stored catalog");
    assert_eq!(catalog.available[0].name, name("資料"));
    assert_eq!(serde_json::to_string(&catalog).unwrap(), stored);
}
