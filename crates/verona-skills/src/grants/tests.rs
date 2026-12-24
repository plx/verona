//! Authorization belongs to one live activation on the selected path (#249).

use super::*;
use crate::snapshot::Inclusion;
use proptest::prelude::*;
use verona_model::{
    entry::{ContextEntry, EntryBase, Retention},
    id::{IdGen, SystemIdGen},
    refs::EventRef,
};
use verona_permissions::{
    matcher::{Matcher, PathBases, ToolInfo},
    rule::{Ceiling, Effect},
};
use verona_types::PermissionMode;

fn requests(indices: &[usize]) -> Vec<Rule> {
    let choices = ["Bash(printf a)", "Bash(printf *)", "Read", "read", "shell"];
    let spellings: Vec<_> = indices.iter().map(|&i| choices[i]).collect();
    skill_allowances(&spellings.join(", ")).expect("valid requests")
}

proptest! {
    #[test]
    fn exact_intersection_preserves_first_occurrences_once(
        wanted in prop::collection::vec(0usize..5, 0..24),
        approved in prop::collection::vec(0usize..5, 0..24),
    ) {
        let (requested, ceiling) = (requests(&wanted), requests(&approved));
        let found = intersection(requested.clone(), &ceiling);
        let expected: Vec<_> = requested.iter().enumerate().filter_map(|(i, rule)| {
            (ceiling.contains(rule) && !requested[..i].contains(rule)).then_some(rule)
        }).collect();
        prop_assert_eq!(found.iter().collect::<Vec<_>>(), expected);
    }
}

fn change(tree: &mut tree::EntryTree, from: &tree::Path, action: CapabilityAction) -> tree::Path {
    let entry = ContextEntry {
        base: EntryBase {
            id: SystemIdGen.next_id(),
            epoch_id: tree.epoch_id(),
            parent: from.head_id(),
            retention: Retention::Region,
            derived_from: vec![],
            defined_by: EventRef {
                session_id: SystemIdGen.next_id(),
                event_id: SystemIdGen.next_id(),
            },
        },
        body: EntryBody::Capability {
            capability_ref: ObjectRef::of(b"manual"),
            action,
        },
    };
    tree.extend(from, vec![entry]).expect("extend path")
}

#[test]
fn revocation_reactivation_and_source_changes_cannot_repurpose_a_grant() {
    let mut tree = tree::EntryTree::new(SystemIdGen.next_id());
    let root = tree.root();
    let active = change(&mut tree, &root, CapabilityAction::Add);
    let removed = change(&mut tree, &active, CapabilityAction::Remove);
    let again = change(&mut tree, &removed, CapabilityAction::Add);
    let skill = Available {
        name: "example".parse().unwrap(),
        description: "Example".into(),
        path: "/skills/example/SKILL.md".into(),
        package_root: "/skills/example".into(),
        boundary: "/skills".into(),
        manual_ref: ObjectRef::of(b"manual"),
        inclusion: Inclusion::Listed,
    };
    let rules = requests(&[0]);
    let permit = Permit {
        name: skill.name.clone(),
        manifest: skill.path.clone(),
        manual_ref: skill.manual_ref,
        activation: active.head_id().unwrap(),
        rules: rules.clone(),
    };
    let permit: Permit = serde_json::from_slice(&serde_json::to_vec(&permit).unwrap()).unwrap();
    let policy = Policy {
        ceilings: BTreeMap::from([(skill.path.clone().try_into().unwrap(), rules)]),
        untrusted_workspace: None,
    };
    let mut catalog = Snapshot {
        max_listing_bytes: 1024,
        available: vec![skill],
    };
    let effective = |path: &tree::Path, catalog: &Snapshot| {
        let mut rules = RuleSet::new();
        policy.include(permit.clone(), catalog, path, &mut rules);
        rules
    };
    let mut rules = effective(&active, &catalog);
    assert_eq!(rules.layer(Layer::Session), permit.rules.as_slice());
    for path in [&root, &removed, &again] {
        assert!(effective(path, &catalog).is_empty());
    }
    catalog.available[0].inclusion = Inclusion::Shadowed;
    assert!(effective(&active, &catalog).is_empty());
    catalog.available[0].inclusion = Inclusion::Listed;
    catalog.available[0].manual_ref = ObjectRef::of(b"other");
    assert!(effective(&active, &catalog).is_empty());

    let decide = |rules: &RuleSet, mode| {
        Matcher::new(rules, PathBases::new("/work"))
            .unwrap()
            .decide(
                &ToolInfo::new("shell").command_arg("command"),
                &serde_json::json!({"command":"printf a"}),
                mode,
            )
            .effect
    };
    assert_eq!(decide(&rules, PermissionMode::Default), Effect::Allow);
    assert_ne!(decide(&rules, PermissionMode::Plan), Effect::Allow);
    rules.set_ceiling(Ceiling {
        managed_allow_only: true,
        ..Ceiling::default()
    });
    assert_ne!(decide(&rules, PermissionMode::Default), Effect::Allow);
}

fn manifest(allowed: &str) -> (Available, Manual) {
    let body =
        format!("---\nname: café\ndescription: Example\nallowed-tools: {allowed}\n---\nUse it.\n");
    let skill = Available {
        name: "café".parse().unwrap(),
        description: "Example".into(),
        path: "/skills/café/SKILL.md".into(),
        package_root: "/skills/café".into(),
        boundary: "/skills".into(),
        manual_ref: ObjectRef::of(body.as_bytes()),
        inclusion: Inclusion::Listed,
    };
    let manual = Manual {
        name: "café".into(),
        description: "Example".into(),
        body,
    };
    (skill, manual)
}

#[test]
fn a_valid_manifest_within_its_ceiling_is_issued_a_permit() {
    let (skill, manual) = manifest("Read Bash(printf a)");
    let policy = Policy {
        ceilings: BTreeMap::from([(skill.path.clone().try_into().unwrap(), requests(&[0]))]),
        untrusted_workspace: None,
    };
    let activation = SystemIdGen.next_id();
    let permit = policy
        .activate(&skill, &manual, activation)
        .expect("a permit for the approved request");
    assert_eq!(permit.name, skill.name);
    assert_eq!(permit.manifest, skill.path);
    assert_eq!(permit.manual_ref, skill.manual_ref);
    assert_eq!(permit.activation, activation);
    assert_eq!(permit.rules, requests(&[0]));

    // The manual's name is a plain capability name and must equal the
    // skill's exactly.
    let renamed = Manual {
        name: "cafe\u{301}".into(),
        ..manual
    };
    assert!(policy.activate(&skill, &renamed, activation).is_none());
}

#[test]
fn a_stored_permit_decodes_and_encodes_byte_for_byte() {
    let stored = concat!(
        r#"{"type":"verona_skill_activation","name":"café","#,
        r#""manifest":"/skills/café/SKILL.md","#,
        r#""manual_ref":"blake3:63f73d82b0478b296e80573f395df7c1d742df983f745a2bad5c10c9d76137f3","#,
        r#""activation":"ent_0123456789012345678901234567890f","#,
        r#""rules":[{"effect":"allow","tool":{"name":"shell"},"args":[{"command":"printf a"}]}]}"#,
    );
    let permit: Permit = serde_json::from_str(stored).expect("stored permit");
    assert_eq!(permit.name.as_str(), "café");
    assert_eq!(serde_json::to_string(&permit).unwrap(), stored);
}

#[test]
fn a_stored_permit_whose_rule_has_an_unknown_field_is_not_read() {
    let permit = |rule: &str| {
        serde_json::from_str::<Permit>(&format!(
            concat!(
                r#"{{"type":"verona_skill_activation","name":"example","#,
                r#""manifest":"/skills/example/SKILL.md","manual_ref":"{}","#,
                r#""activation":"ent_0123456789012345678901234567890f","rules":[{}]}}"#,
            ),
            ObjectRef::of(b"manual"),
            rule
        ))
    };
    permit(r#"{"effect":"allow","tool":{"name":"shell"}}"#).unwrap();
    let error = permit(r#"{"effect":"allow","tool":{"name":"shell"},"until":"2027-01-01"}"#)
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("unknown field `until`"), "{error}");
}
