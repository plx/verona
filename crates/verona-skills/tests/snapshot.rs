//! Bounded metadata listing and deterministic collision handling (#207).

#![cfg(test)]

use proptest::prelude::*;
use verona_model::{capability::Index, id::ObjectRef};
use verona_skills::{
    discover::{Discovery, LocatedSkill, Root},
    skill::{Skill, SkillName},
    snapshot::{Inclusion, Snapshot},
};

fn skill(name: &str, description: &str, parent: &str) -> LocatedSkill {
    let root = std::path::PathBuf::from(parent);
    let source =
        format!("---\nname: {name}\ndescription: {description}\n---\nInstructions from {parent}.");
    LocatedSkill {
        package_root: root.join(name),
        path: root.join(name).join("SKILL.md"),
        root: Root {
            directory: root.clone(),
            boundary: root,
        },
        skill: Skill::parse(name, &source).expect("valid manifest"),
        source,
    }
}

fn capture(discovery: &Discovery, cap: usize) -> (Snapshot, Index) {
    let mut selected = Index::default();
    let snapshot = Snapshot::capture(discovery, cap, |manual, inclusion| {
        let reference = ObjectRef::of(manual.body.as_bytes());
        if inclusion == Inclusion::Listed {
            selected.insert(manual, reference)?;
        }
        Ok::<_, verona_model::capability::CapabilityError>(reference)
    })
    .expect("record valid catalog");
    (snapshot, selected)
}

#[test]
fn oversized_winner_keeps_its_precedence_and_a_later_small_skill_can_fit() {
    let discovery = Discovery {
        skills: vec![
            skill("large", "Much longer than the budget.", "project"),
            skill("large", "X", "user"),
            skill("小", "可", "user"),
        ],
        problems: vec![],
    };
    let cap = Index::HEADING.len() + "小: 可".len();
    let (snapshot, selected) = capture(&discovery, cap);
    assert_eq!(selected.lines(), "小: 可");
    assert_eq!(
        snapshot
            .available
            .iter()
            .map(|s| s.inclusion)
            .collect::<Vec<_>>(),
        [Inclusion::OverLimit, Inclusion::Shadowed, Inclusion::Listed]
    );
    let name = |text: &str| SkillName::new(text).unwrap();
    assert!(snapshot.listed(&name("large")).is_none());
    assert_eq!(
        snapshot.listed(&name("小")).unwrap().manual_ref,
        selected.get("小").unwrap().reference
    );
}

proptest! {
    #[test]
    fn bounded_selection_always_yields_unique_complete_lines(names in prop::collection::vec(0u8..12,0..35), cap in 0usize..500) {
        let discovery=Discovery{skills:names.iter().enumerate().map(|(i,n)|skill(&format!("skill-{n}"),"Éclair 漢字",&format!("root-{i}"))).collect(),problems:vec![]};
        let (snapshot,selected)=capture(&discovery,cap);
        let rendered=if selected.is_empty(){String::new()}else{format!("{}{}",Index::HEADING,selected.lines())};
        prop_assert!(rendered.len()<=cap);
        prop_assert_eq!(snapshot.available.len(),names.len());
        let mut seen=std::collections::BTreeSet::new();
        for source in &snapshot.available {
            prop_assert_eq!(source.inclusion==Inclusion::Shadowed,!seen.insert(&source.name));
            if source.inclusion==Inclusion::Listed {
                prop_assert_eq!(selected.get(source.name.as_str()).map(|s|s.reference),Some(source.manual_ref));
            }
        }
        prop_assert_eq!(capture(&discovery,cap).0,snapshot);
    }
}
