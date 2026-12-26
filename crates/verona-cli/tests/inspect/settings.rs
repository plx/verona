//! Historical settings through the read-only command (#698).
use super::{diffs::session, *};
use serde_json::json;
use verona_model::{
    control::{ConfigApplied, ConfigLayer, ControlChange, DecisionKind},
    id::{ObjectRef, Seq},
    refs::SourceRef,
};
use verona_protocol::command::{Control, Effort, PermissionMode};

fn layer(writer: &mut Session, values_ref: ObjectRef, source: SourceRef) -> EventRef {
    writer
        .commit(vec![EventDraft::new(
            writer.next_id(),
            ActorRef::Harness,
            Payload::ConfigApplied(ConfigApplied {
                layer: ConfigLayer::Project,
                values_ref,
                source: Some(source),
            }),
        )])
        .expect("commit the project configuration layer")[0]
}

fn choose_settings(writer: &mut Session, role: &str) {
    writer
        .set_control(Control::Role { role: role.into() })
        .expect("record user selection");
    writer
        .set_control(Control::ModelOverride {
            role: role.into(),
            provider: "local".into(),
            model: "demo\tpin".into(),
            effort: Some(Effort::High),
        })
        .expect("record user selection");
    writer
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .expect("record user selection");
    writer
        .commit(vec![EventDraft::new(
            writer.next_id(),
            ActorRef::User,
            Payload::ControlChanged(ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode: ApprovalMode::AcceptAll,
            }),
        )])
        .expect("record user selection");
}

#[test]
fn history_keeps_user_controls_and_only_displays_layer_references() {
    let f = Fixture::new();
    let store = Arc::new(ProjectStore::open(f.project(), Arc::new(ModelIndexer)).unwrap());
    let mut writer = session(&store);
    let id = writer.id().to_string();
    let config = writer
        .put_json(&json!({
            "permissions":{"default_mode":"accept-edits"},
            "custom":"PRIVATE_VALUE"
        }))
        .unwrap();
    let digest = ObjectRef::of(b"opaque digest");
    let applied = layer(
        &mut writer,
        config,
        SourceRef::External {
            locator: "PRIVATE_LOCATOR".into(),
            digest: Some(digest),
        },
    );
    let at = writer.head();
    let role = "auditor\n\u{1b}[31m";
    choose_settings(&mut writer, role);
    // A later ambient setting cannot erase the explicit user selection.
    let update = writer
        .put_json(&json!({"permissions":{"default_mode":"bypass"}}))
        .unwrap();
    layer(
        &mut writer,
        update,
        serde_json::from_value(json!({
            "type":"future_source","opaque":"PRIVATE_UNKNOWN"
        }))
        .unwrap(),
    );
    let before = store.read_events(&writer.id(), Seq::ZERO).unwrap();
    let head = writer.head();
    let session_id = writer.id();
    drop(writer);
    fs::create_dir_all(f.root.join(".verona")).unwrap();
    fs::write(f.root.join(".verona/config.toml"), "INVALID [CURRENT").unwrap();

    let past = f.json(&["settings", "--session", &id, "--through", &at.to_string()]);
    assert_eq!(past["session_id"], id);
    assert_eq!(past["as_of_seq"], json!(at));
    assert_eq!(past["permission_mode"], "accept-edits");
    assert_eq!(past["role"], "main");
    assert_eq!(past["model_overrides"], json!({}));
    assert_eq!(past["approval_modes"]["lifecycle_proposal"], "manual");
    assert_eq!(
        past["layers"],
        json!([{
            "layer":"project","applied_by":applied,"values_ref":config,
            "source":{"type":"external","digest":digest}
        }])
    );
    let now = f.json(&["settings"]);
    assert_eq!(now["session_id"], id);
    assert_eq!(now["as_of_seq"], json!(head));
    assert_eq!(now["role"], role);
    assert_eq!(now["permission_mode"], "plan");
    assert_eq!(now["approval_modes"]["lifecycle_proposal"], "accept_all");
    assert_eq!(
        now["model_overrides"][role],
        json!({
            "provider":"local","model":"demo\tpin","effort":"high"
        })
    );
    let layers = now["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 5);
    assert_eq!(layers[0], past["layers"][0]);
    assert_eq!(layers[1]["layer"], "user_action");
    assert_eq!(layers[4]["source"], json!({"type":"unknown"}));
    let text = f.output(&["settings", "--session", &id]);
    assert!(text.contains(r"auditor\n\u001B[31m"), "{text}");
    assert!(text.contains("demo\\tpin") && text.contains("high"));
    assert!(
        text.contains("plan")
            && text.contains("accept_all")
            && text.contains(&applied.event_id.to_string())
    );
    assert!(!text.contains('\u{1b}'));
    for answer in [past.to_string(), now.to_string(), text] {
        assert!(!answer.contains("PRIVATE_"), "{answer}");
    }
    assert_eq!(store.read_events(&session_id, Seq::ZERO).unwrap(), before);
}

#[test]
fn a_cleared_pin_stays_visible_at_its_event_and_the_catalog_stays_fixed() {
    let f = Fixture::new();
    let store = Arc::new(ProjectStore::open(f.project(), Arc::new(ModelIndexer)).unwrap());
    let objects = Arc::clone(store.objects());
    let env = SessionEnv::new(Arc::<ProjectStore>::clone(&store), objects);
    let session = Session::create(env).unwrap();
    let mut writer = AgentLoop::start(
        session,
        LoopSetup {
            adapter: Arc::new(ScriptedProvider::new(Script::new())),
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble: RequestPreamble::default(),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("base")),
        },
    )
    .unwrap()
    .into_session();
    let catalog = writer.settings().unwrap().catalog_ref().unwrap();
    writer
        .set_control(Control::ModelOverride {
            role: "main".into(),
            provider: "local".into(),
            model: "temporary".into(),
            effort: None,
        })
        .unwrap();
    let selected = writer.head().to_string();
    writer
        .set_control(Control::ClearModelOverride {
            role: "main".into(),
        })
        .unwrap();
    let old = f.json(&["settings", "--through", &selected]);
    let now = f.json(&["settings"]);
    assert_eq!(old["catalog_ref"], json!(catalog));
    assert_eq!(now["catalog_ref"], old["catalog_ref"]);
    assert_eq!(old["model_overrides"]["main"]["model"], "temporary");
    assert_eq!(now["model_overrides"], json!({}));

    let missing = ObjectRef::of(b"no such settings");
    layer(&mut writer, missing, SourceRef::Object { object: missing });
    let failed = f.run(&["settings"]);
    assert!(!failed.status.success());
    assert_eq!(failed.stdout, b"");
    let shown = String::from_utf8_lossy(&failed.stderr);
    assert!(shown.contains("cannot read recorded settings"), "{shown}");
    let cause = format!(": object {} not found\n", missing.as_digest());
    assert!(shown.ends_with(&cause), "{shown}");
    assert_eq!(f.json(&["settings", "--through", &selected]), old);
}

#[test]
fn bad_later_values_cannot_break_an_earlier_read_or_disclose_decoder_input() {
    let f = Fixture::new();
    let store = Arc::new(ProjectStore::open(f.project(), Arc::new(ModelIndexer)).unwrap());
    let mut writer = session(&store);
    let first = writer.head().to_string();
    let before = f.json(&["settings", "--through", &first]);
    let value = writer
        .put_json(&json!({"verona_settings":"PRIVATE_UNKNOWN_TYPE"}))
        .unwrap();
    layer(&mut writer, value, SourceRef::Object { object: value });
    for args in [
        &["settings", "--json"][..],
        &["settings", "--through", "0"],
        &["settings", "--through", "18446744073709551615"],
        &[
            "settings",
            "--session",
            &SystemIdGen.next_id::<SessionId>().to_string(),
        ],
    ] {
        let out = f.run(args);
        assert!(!out.status.success());
        assert_eq!(out.stdout, b"");
        assert_ne!(out.stderr, b"");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("PRIVATE_"));
    }
    assert_eq!(f.json(&["settings", "--through", &first]), before);
}
