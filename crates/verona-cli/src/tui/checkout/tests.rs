//! Checkout through the inspector's production input and paint paths (#1640).

use crossterm::event::{Event, KeyCode};
use verona_config::{
    layer::{Layer, LayerData},
    schema::Schema,
};

use super::*;
use crate::tui::{Panel, tests::Client};

fn config(user: &str, project: &str, trusted: bool) -> Config {
    let mut config = Config::from_layers(
        Schema::builtin(),
        vec![
            LayerData::from_toml(Layer::User, "VT_PRIVATE_user", user).unwrap(),
            LayerData::from_toml(Layer::Project, "VT_PRIVATE_project", project).unwrap(),
        ],
    )
    .unwrap();
    config.set_workspace_trusted(trusted);
    config
}

fn inspect(config: &Config) -> Client {
    // Exercise the relevant readers without discovering anything in the
    // developer's environment. The PTY runs the whole list in a private home.
    let root = tempfile::tempdir().unwrap();
    let cwd = settings::working_directory(Some(root.path())).unwrap();
    let layout = StorageLayout::under_home(root.path());
    let host = config.host_settings().unwrap();
    let views = Views {
        config,
        host: &host,
        layout: &layout,
        cwd: &cwd,
    };
    let mut findings = Findings::default();
    for reader in SETTINGS {
        if (reader.owns(&BUDGETS.path())
            || reader.owns(&LSP.path())
            || reader.owns(&DECISION.path()))
            && let Err(error) = (reader.read)(&views)
        {
            findings.failed(reader, &error);
        }
    }
    let mut client = Client::new(60, 18);
    client.app.checkout = Checkout::project(config, &host, findings).unwrap();
    client.key(KeyCode::Char('c'));
    client
}

fn filter(client: &mut Client, text: &str) {
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste(text.into()));
    client.key(KeyCode::Enter);
}

fn screen(client: &Client) -> String {
    (0..client.buffer().area.height)
        .map(|row| client.line(row))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_private(client: &Client) {
    assert!(!screen(client).contains("VT_PRIVATE"));
    assert!(!format!("{:?}", client.tree()).contains("VT_PRIVATE"));
    let checkout = &client.app.checkout;
    assert!(!format!("{:?}", checkout.settings).contains("VT_PRIVATE"));
    assert!(!format!("{:?}", checkout.diagnostics).contains("VT_PRIVATE"));
}

#[test]
fn owners_distinguish_the_merge_host_and_execution_in_both_palettes() {
    for trusted in [false, true] {
        let config = config(
            "budgets.session.tokens=50000\nlsp.tools=false\nlsp.diagnostics.limit=12",
            "budgets.session.tokens=5\nlsp.tools=true\nlsp.diagnostics.limit=42",
            trusted,
        );
        let mut client = inspect(&config);
        let heading = if trusted { "Trusted" } else { "Untrusted" };
        for (width, height) in [(60, 18), (96, 28), (140, 42)] {
            client.resize(width, height);
            for _ in 0..2 {
                assert!(client.line(3).contains(heading));
                assert!(client.line(3).contains("d Diagnostics"));
                assert!(client.line(4).contains("/ Filter"));
                filter(&mut client, "budgets.session.tokens");
                let painted = screen(&client);
                for fact in [
                    "Merged     5 · project",
                    "Applied    50000 · user",
                    "Authority  Host only",
                    "Project and local cannot set it.",
                    "Earlier sources",
                    "Owner      verona-core",
                ] {
                    assert!(painted.contains(fact), "missing {fact}");
                }
                assert_private(&client);
                client.key(KeyCode::Esc);
                filter(&mut client, "lsp.tools");
                let painted = screen(&client);
                assert!(painted.contains("Merged     true · project"));
                assert!(painted.contains("Applied    false · user"));
                assert!(painted.contains("Authority  Host only"));
                client.key(KeyCode::Esc);
                filter(&mut client, "lsp.diagnostics.limit");
                let painted = screen(&client);
                if trusted {
                    assert!(painted.contains("Applied    42 · project"));
                } else {
                    assert!(painted.contains("Applied    12 · user"));
                    assert!(painted.contains("ignored until trusted"));
                }
                client.key(KeyCode::Esc);
                client.key(KeyCode::Char('t'));
            }
        }
    }
}

#[test]
fn ignored_replacements_keep_the_owners_leaves_and_their_sources_searchable() {
    let user = "budgets.session.tokens=50000\nlsp.tools=true\nlsp.diagnostics.limit=12";
    let project = "budgets.session='VT_PRIVATE_parent'\nlsp.diagnostics=false\nlsp.tools.flag=true";
    let mut client = inspect(&config(user, project, false));
    for (key, merged, applied) in [
        ("budgets.session.tokens", "masked by project", "50000"),
        ("lsp.diagnostics.limit", "masked by project", "12"),
        ("lsp.tools", "table · project", "true"),
    ] {
        filter(&mut client, key);
        let painted = screen(&client);
        assert!(painted.contains(&format!("Merged     {merged}")), "{key}");
        assert!(
            painted.contains(&format!("Applied    {applied} · user")),
            "{key}"
        );
        assert_private(&client);
        client.key(KeyCode::Esc);
    }

    // A trusted checkout still cannot set budgets. Its diagnostics do
    // reach the execution reader, so the hidden host limit no longer wins.
    let mut client = inspect(&config(user, project, true));
    filter(&mut client, "budgets.session.tokens");
    assert!(screen(&client).contains("Applied    50000 · user"));
    client.key(KeyCode::Esc);
    filter(&mut client, "lsp.diagnostics.limit");
    assert!(client.app.browser().selected().is_none());
    assert_private(&client);
}

#[test]
fn a_table_cannot_extend_checkout_authority_at_a_host_key() {
    let project = r#"
lsp.tools.flag = "VT_PRIVATE_tool"
lsp."tools.flag" = "VT_PRIVATE_dot"
instructions.external_imports.path = "VT_PRIVATE_import"
"#;
    for trusted in [false, true] {
        let mut client = inspect(&config("", project, trusted));
        client.resize(140, 42);
        for key in ["lsp.tools.flag", "instructions.external_imports.path"] {
            filter(&mut client, key);
            let painted = screen(&client);
            assert!(painted.contains("Authority  Host only"), "{key}");
            assert!(painted.contains("Applied    unknown"));
            assert_private(&client);
            client.key(KeyCode::Esc);
        }
        filter(&mut client, r#"lsp."tools.flag""#);
        assert!(screen(&client).contains("Authority  Host + trusted checkout"));
        assert_private(&client);
    }
}

#[test]
fn an_invalid_host_budget_keeps_its_diagnostic_link_even_under_a_replaced_parent() {
    let scalar = "budgets.session.tokens='VT_PRIVATE_invalid'";
    let table = "budgets.session.tokens.value='VT_PRIVATE_invalid'";
    for (user, project, merged) in [
        (scalar, "budgets.session=5", "masked by project"),
        (table, "budgets.session=5", "masked by project"),
        (table, "", "table · user"),
    ] {
        let mut client = inspect(&config(user, project, true));
        filter(&mut client, "lsp");
        let bookmark = client.buffer().clone();
        client.key(KeyCode::Char('d'));
        filter(&mut client, "budgets.session.tokens");
        let key = BUDGETS.key(["session", "tokens"]);
        assert_eq!(client.focus(), &Id::Row(Item::Diagnostic(Some(key))));
        assert!(screen(&client).contains("Validation failed"));
        assert_private(&client);
        client.key(KeyCode::Enter);
        assert_eq!(client.focus(), &Id::Detail);
        assert!(screen(&client).contains(&format!("Merged     {merged}")));
        assert!(screen(&client).contains("Applied    unknown"));
        assert_private(&client);
        client.key(KeyCode::Esc);
        assert_eq!(client.buffer(), &bookmark);
    }
}

#[test]
fn a_project_table_in_place_of_the_lsp_limit_only_fails_a_trusted_read() {
    let project = "lsp.diagnostics.limit.value='VT_PRIVATE_invalid'";
    for (trusted, applied) in [(false, "10 · default"), (true, "unknown")] {
        let mut client = inspect(&config("", project, trusted));
        filter(&mut client, "lsp.diagnostics.limit");
        let key = LSP.key(["diagnostics", "limit"]);
        assert_eq!(client.focus(), &Id::Row(Item::Setting(key.clone())));
        let painted = screen(&client);
        assert!(painted.contains("Merged     table · project"));
        assert!(painted.contains(&format!("Applied    {applied}")));
        assert_eq!(
            client
                .app
                .checkout
                .diagnostics
                .row(&Item::Diagnostic(Some(key)))
                .is_some(),
            trusted
        );
        assert_private(&client);
    }
}

#[test]
fn an_explicitly_empty_section_keeps_its_sources() {
    let mut client = inspect(&config("[permissions]", "[permissions]", false));
    client.resize(140, 42);
    filter(&mut client, "[permissions]");
    let painted = screen(&client);
    assert!(painted.contains("Merged     empty table · project"));
    let earlier = painted.split_once("Earlier sources").unwrap().1;
    assert!(earlier.contains("user "));
    assert!(!painted.contains("No settings supplied"));
    assert_private(&client);
}

#[test]
fn sections_count_their_supplied_keys_even_when_no_child_fits_the_listing() {
    let mut project = format!("ask_user.{}=true\n[roles.main.params]\n", "x".repeat(1025));
    project.extend((0..MAX_ROWS).map(|n| format!("k{n}=true\n")));
    let mut client = inspect(&config("web_search.hosted=true", &project, false));
    assert_eq!(
        client.tree().node(client.focus()).unwrap().position,
        Some((1, MAX_ROWS))
    );
    // The first section loses a long key. The second sorts after a full
    // listing. Both section rows and the display-limit warning must remain.
    for section in ["ask_user", "web_search"] {
        filter(&mut client, section);
        let node = client.tree().node(client.focus()).unwrap();
        assert_eq!(node.name, format!("[{section}]"));
        assert_eq!(node.position, Some((1, 1)));
        assert!(screen(&client).contains("Keys       1"));
        client.key(KeyCode::Esc);
    }
    client.key(KeyCode::Char('d'));
    filter(&mut client, "Other diagnostics");
    assert!(screen(&client).contains("Some keys exceed"));
}

#[test]
fn only_the_host_can_supply_decision_points_shadow_and_backend_settings() {
    let project = r#"
decision.points."route.east".backend = "VT_PRIVATE_backend"
decision.shadow.revision = "VT_PRIVATE_revision"
decision.local.endpoint = "VT_PRIVATE_endpoint"
decision.jev.timeout_ms = 1000
decision.subq.max_attempts = 2
decision.rules = []
"#;
    for trusted in [false, true] {
        let mut client = inspect(&config("", project, trusted));
        // Invalid backend data in a project never reaches the host reader.
        assert!(client.app.checkout.diagnostics.selected().is_none());
        client.resize(140, 42);
        for key in [
            r#"decision.points."route.east".backend"#,
            "decision.shadow.revision",
            "decision.local.endpoint",
            "decision.jev.timeout_ms",
            "decision.subq.max_attempts",
        ] {
            filter(&mut client, key);
            let painted = screen(&client);
            assert!(painted.contains("Authority  Host only"), "{key}");
            assert!(painted.contains("Project and local cannot set it."));
            assert!(painted.contains("Applied    unknown"));
            assert_private(&client);
            client.key(KeyCode::Esc);
        }
        filter(&mut client, "decision.rules");
        assert!(screen(&client).contains("Authority  Per-key rules"));
        assert!(!screen(&client).contains("Project and local cannot set it."));
    }
}

#[test]
fn registry_has_empty_sections_and_arrays_are_single_leaves_with_ordered_sources() {
    let key = r#"roles."audit.east".params.entries"#;
    let text = format!("{key}=[{{secret='VT_PRIVATE_hidden'}}]");
    let mut layers: Vec<_> = [Layer::User, Layer::Project, Layer::Personal, Layer::Local]
        .into_iter()
        .map(|layer| LayerData::from_toml(layer, "VT_PRIVATE_file", &text).unwrap())
        .collect();
    layers.push(LayerData::from_flags([&text]).unwrap());
    let config = Config::from_layers(Schema::builtin(), layers).unwrap();
    let mut client = inspect(&config);
    for section in config.schema().sections() {
        let row = client
            .app
            .checkout
            .settings
            .row(&Item::Setting(section.path()))
            .unwrap();
        assert_eq!(row.label, format!("[{}]", section.name));
        assert_eq!(
            row.detail.iter().any(|s| s == "No settings supplied"),
            section.name != "roles"
        );
    }
    filter(&mut client, "audit.east");
    let id = Id::Row(Item::Setting(KeyPath::new([
        "roles",
        "audit.east",
        "params",
        "entries",
    ])));
    assert_eq!(client.focus(), &id);
    let node = client.tree().node(&id).unwrap();
    assert_eq!(node.name, key);
    assert_eq!(node.position, Some((1, 1)));
    client.resize(140, 42);
    let painted = screen(&client);
    assert!(painted.contains("Merged     redacted · flags"));
    assert!(painted.contains("Applied    unknown"));
    assert!(painted.contains("Type       array"));
    let mut earlier = painted.split_once("Earlier sources").unwrap().1;
    for place in ["user ", "project ", "personal ", "local "] {
        earlier = earlier.split_once(place).unwrap().1;
    }
    assert_private(&client);
    client.key(KeyCode::Esc);
    filter(&mut client, "VT_PRIVATE");
    assert!(client.app.browser().selected().is_none());
    assert!(screen(&client).contains("No matches"));
}

#[test]
fn a_failed_validation_links_through_a_conflicting_filter_and_back_restores_every_cell() {
    let mut user = "budgets.session.tokens='VT_PRIVATE_invalid'\n".to_owned();
    user.extend((0..32).map(|n| format!("roles.\"audit.east\".params.key{n}=false\n")));
    let mut client = inspect(&config(&user, "", false));
    filter(&mut client, "audit.east");
    client.key(KeyCode::End);
    client.key(KeyCode::Up);
    let bookmark = client.buffer().clone();
    let nodes = client.tree().nodes.clone();
    let button = client.tree().node(&Id::Diagnostics).unwrap().bounds;
    let key = BUDGETS.key(["session", "tokens"]);
    for pointer in [false, true] {
        if pointer {
            client.click(button.x + 1, button.y);
        } else {
            client.key(KeyCode::Char('d'));
        }
        let diagnostic = Id::Row(Item::Diagnostic(Some(key.clone())));
        assert_eq!(client.focus(), &diagnostic);
        assert!(screen(&client).contains("Validation failed"));
        assert_private(&client);
        if pointer {
            let open = client.tree().node(&Id::OpenSetting(key.clone())).unwrap();
            assert_eq!(open.role, Role::Button);
            assert!(client.line(open.bounds.y).contains("Open setting"));
            client.click(open.bounds.x + 1, open.bounds.y);
        } else {
            client.key(KeyCode::Enter);
        }
        assert_eq!(client.focus(), &Id::Detail);
        let setting = Id::Row(Item::Setting(key.clone()));
        assert_eq!(client.tree().node(&setting).unwrap().selected, Some(true));
        assert!(screen(&client).contains("Applied    unknown"));
        assert_private(&client);
        assert!(client.tree().node(&Id::OpenSetting(key.clone())).is_none());
        if pointer {
            let back = client.tree().node(&Id::CheckoutBack).unwrap().bounds;
            client.click(back.x + 1, back.y);
        } else {
            client.key(KeyCode::Esc);
        }
        assert_eq!(client.buffer(), &bookmark);
        assert_eq!(client.tree().nodes, nodes);
    }
}

#[test]
fn a_broken_checkout_does_not_end_inspection_or_expose_its_parse_error() {
    let mut client = Client::new(60, 18);
    let error = LayerData::from_toml(Layer::Project, "VT_PRIVATE_file", "bad=VT_PRIVATE_value")
        .unwrap_err();
    client.app.checkout = Checkout::failed(&error.into());
    client.key(KeyCode::Char('c'));
    assert!(screen(&client).contains("Invalid TOML · project"));
    assert_private(&client);
    client.key(KeyCode::Char('g'));
    assert_eq!(client.app.panel, Panel::Guide);
    assert!(screen(&client).contains("Find recordings"));
}

#[test]
fn hostile_key_names_are_escaped_and_credentials_and_commands_stay_private() {
    let project = r#"
checks.after_edit = 'VT_PRIVATE_command'
lab."release.notes"."title\u001B\u202E" = 'VT_PRIVATE_note'
lsp.tools = true
"#;
    let host = "credentials.openai.env=['VT_PRIVATE_key']";
    let mut client = inspect(&config(host, project, false));
    client.resize(140, 42);
    filter(&mut client, "release.notes");
    let row = client.tree().node(client.focus()).unwrap();
    assert_eq!(row.name, r#"lab."release.notes"."title\u001B\u202E""#);
    assert!(screen(&client).contains(&row.name));
    assert_private(&client);
    for key in ["checks.after_edit", "credentials.openai.env"] {
        client.key(KeyCode::Esc);
        filter(&mut client, key);
        let painted = screen(&client);
        assert!(painted.contains("Merged     redacted"));
        assert!(painted.contains("Applied    unknown"));
        if key == "checks.after_edit" {
            assert!(painted.contains("Checkout ignored until trusted"));
        }
        assert_private(&client);
    }
    client.key(KeyCode::Esc);
    filter(&mut client, "lsp.tools");
    assert!(screen(&client).contains("Applied    false · default"));
}

#[test]
fn a_filter_started_before_project_open_survives_a_successful_or_failed_read() {
    let root = tempfile::tempdir().unwrap();
    let here = settings::working_directory(Some(root.path())).unwrap();
    for available in [true, false] {
        let mut client = Client::new(60, 18);
        client.key(KeyCode::Char('c'));
        client.key(KeyCode::Char('/'));
        client.key(KeyCode::Char('q'));
        assert!(client.line(4).contains("q▏"));

        // Hold the worker at the loading state without reading the host.
        client.app.project = Some(here.clone());
        client.app.checkout.view = View::Loading;
        client.draw();
        client.key(KeyCode::Backspace);
        client.event(&Event::Paste("budgets.session.tokens".into()));
        let panel = if available {
            let config = config("budgets.session.tokens=50000", "", false);
            Checkout::project(
                &config,
                &config.host_settings().unwrap(),
                Findings::default(),
            )
            .unwrap()
        } else {
            Checkout::failed(&anyhow::anyhow!("VT_PRIVATE_error"))
        };
        client
            .app
            .complete(Completion::Checkout(here.clone(), Box::new(panel)));
        client.draw();
        assert_eq!(client.focus(), &Id::Filter);
        assert!(client.line(4).contains("budgets.session.tokens▏"));
        assert_eq!(screen(&client).contains("50000"), available);
        assert_eq!(client.app.browser().selected().is_some(), available);
        client.key(KeyCode::Char('q'));
        client.key(KeyCode::Esc);
        assert!(!client.app.browser().filtered());
        assert!(client.app.browser().selected().is_some());
        assert_private(&client);
    }
}

#[test]
fn stale_or_duplicate_checkout_completions_cannot_replace_the_panel() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let here = settings::working_directory(Some(root.path())).unwrap();
    let elsewhere = settings::working_directory(Some(other.path())).unwrap();
    let mut client = Client::new(60, 18);
    client.key(KeyCode::Char('c'));
    assert_eq!(client.focus(), &Id::List);
    assert!(client.line(3).contains("Reading checkout"));
    // Model an in-flight worker without opening any host files.
    client.app.project = Some(here.clone());
    client.app.checkout.view = View::Loading;
    let result = || Box::new(Checkout::failed(&anyhow::anyhow!("VT_PRIVATE_error")));
    client
        .app
        .complete(Completion::Checkout(elsewhere, result()));
    client.draw();
    assert_eq!(client.focus(), &Id::List);
    assert!(client.line(3).contains("Reading checkout"));
    client.key(KeyCode::Char('g'));
    client
        .app
        .complete(Completion::Checkout(here.clone(), result()));
    client.draw();
    assert!(screen(&client).contains("Find recordings"));
    client
        .app
        .complete(Completion::Checkout(here, Box::new(Checkout::new())));
    client.draw();
    client.key(KeyCode::Char('c'));
    assert!(screen(&client).contains("Checkout unavailable"));
    assert_private(&client);
}
