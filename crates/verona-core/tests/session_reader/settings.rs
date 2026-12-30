//! Effective settings at a committed position, independent of later changes (#673).

use super::*;
use verona_config::load::Loader;
use verona_core::{
    api::{ApiError, SettingsReadError},
    controls::SettingsError,
    session::EventDraft,
};
use verona_model::{
    apply::Payload,
    control::{ConfigApplied, ConfigLayer},
    id::ObjectRef,
    refs::{ActorRef, SourceRef},
};
use verona_protocol::command::Effort;

fn apply_layer(writer: &mut Session, values_ref: ObjectRef) -> Seq {
    writer
        .commit(vec![EventDraft::new(
            writer.next_id(),
            ActorRef::Harness,
            Payload::ConfigApplied(ConfigApplied {
                layer: ConfigLayer::Project,
                values_ref,
                source: None,
            }),
        )])
        .expect("record a resolved project layer");
    writer.head()
}

#[test]
fn refresh_replaces_ambient_layers_and_keeps_explicit_user_choices() {
    let (env, mut agent) = session(Script::new());
    let writer = agent.session_mut();
    let reader = writer.reader();
    let created = reader.settings_at(Seq::new(1)).unwrap();
    assert!(created.ambient().is_empty());
    assert!(matches!(
        created.loop_config(),
        Err(SettingsError::MissingLoop)
    ));
    assert!(created.catalog_ref().is_none());
    let catalog = writer.settings().unwrap().catalog_ref().unwrap();
    let table = writer
        .put_json(&json!({"permissions":{"default_mode":"plan"},"old":true}))
        .unwrap();
    let before = apply_layer(writer, table);
    let refresh = |writer: &mut Session, mode: &str| {
        let config = Loader::new()
            .flag(format!("permissions.default_mode={mode}"))
            .load()
            .unwrap();
        writer.apply_config(&config).unwrap();
        writer.head()
    };
    let refreshed = refresh(writer, "accept-edits");
    let selected = writer
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    let after = refresh(writer, "bypass");
    let state = reader.state_at(after).unwrap();
    let layer = state.config.latest(ConfigLayer::UserAction).unwrap();
    assert_eq!(layer.applied_by, selected);
    assert!(
        matches!(&layer.config.source, Some(SourceRef::External { locator, .. }) if locator == "set_control")
    );
    drop(agent);

    let cold = SessionReader::open(&env, reader.id()).unwrap();
    let old = cold.settings_at(before).unwrap();
    assert_eq!(old.ambient()["old"].as_bool(), Some(true));
    assert_eq!(old.permission_mode(), verona_types::PermissionMode::Plan);
    let reset = cold.settings_at(refreshed).unwrap();
    assert!(!reset.ambient().contains_key("old"));
    assert_eq!(
        reset.permission_mode(),
        verona_types::PermissionMode::AcceptEdits
    );
    let current = cold.settings_at(after).unwrap();
    assert_eq!(
        current.ambient()["permissions"]["default_mode"].as_str(),
        Some("bypass")
    );
    assert_eq!(
        current.permission_mode(),
        verona_types::PermissionMode::Plan
    );
    assert_eq!(current.catalog_ref(), Some(catalog));
    assert_eq!(
        current.loop_config().unwrap().model,
        ModelConfig::new("demo")
    );
    assert_eq!(cold.head().unwrap(), after);
}

#[test]
fn only_objects_referenced_by_the_selected_history_are_needed() {
    for missing in [false, true] {
        let objects = Arc::new(MemoryObjectStore::new());
        let env = SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().unwrap()),
            Arc::<MemoryObjectStore>::clone(&objects),
        );
        let mut writer = Session::create(env).unwrap();
        let reader = writer.reader();
        let stable = writer.head();
        let broken = if missing {
            ObjectRef::of(b"missing")
        } else {
            writer
                .put_json(&json!({"verona_settings":"unknown"}))
                .unwrap()
        };
        let after = apply_layer(&mut writer, broken);
        let count = objects.len();
        assert!(reader.settings_at(stable).unwrap().ambient().is_empty());
        let error = reader.settings_at(after).unwrap_err();
        if missing {
            assert!(matches!(
                error,
                SettingsReadError::Settings(SettingsError::Store(_))
            ));
        } else {
            assert!(
                matches!(error, SettingsReadError::Settings(SettingsError::Decode { object, .. }) if object == broken)
            );
        }
        for at in [Seq::ZERO, after.next().unwrap()] {
            assert!(
                matches!(reader.settings_at(at), Err(SettingsReadError::Read(ApiError::Unavailable { through, .. })) if through == at)
            );
        }
        assert_eq!(reader.head().unwrap(), after);
        assert_eq!(objects.len(), count);
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(24))]
    #[test]
    fn earlier_settings_match_the_writer_as_controls_advance(
        changes in proptest::collection::vec(0u8..4, 1..10),
    ) {
        let (env, mut agent) = session(Script::new());
        let writer = agent.session_mut();
        let reader = writer.reader();
        let mut saved = vec![(writer.head(), writer.settings().unwrap())];
        for (i, action) in changes.into_iter().enumerate() {
            let control = match action {
                0 => Control::Role { role: format!("review-{i}").into() },
                1 => Control::ModelOverride {
                    role: "main".into(), provider: "scripted".into(), model: format!("pin-{i}").into(),
                    effort: Some(Effort::High),
                },
                2 => Control::ClearModelOverride { role: "main".into() },
                _ => Control::PermissionMode { mode: PermissionMode::Plan },
            };
            writer.set_control(control).unwrap();
            saved.push((writer.head(), writer.settings().unwrap()));
        }
        let check = |observer: &SessionReader| {
            for (at, expected) in &saved {
                let settings = observer.settings_at(*at).unwrap();
                assert_eq!(settings.role(), expected.role());
                assert_eq!(settings.overrides(), expected.overrides());
                assert_eq!(settings.permission_mode(), expected.permission_mode());
            }
        };
        check(&reader);
        drop(agent);
        check(&SessionReader::open(&env, reader.id()).unwrap());
    }
}
