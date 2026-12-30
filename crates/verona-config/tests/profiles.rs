//! Profile authority, load order, and effective change notifications (#192).

#![cfg(test)]

#[path = "../../verona-testkit/tests/layered-config/mod.rs"]
mod fixture;

use std::fs;

use proptest::prelude::*;
use verona_config::layer::{KeyPath, Layer, Origin};
use verona_config::load::{Config, Loader, local_file, project_file};
use verona_config::watch::ConfigWatcher;
use verona_testkit::checkout::config_root;

use fixture::{scratch, write};

fn key(path: &str) -> KeyPath {
    KeyPath::parse(path).expect("valid fixture key")
}

#[test]
fn profiles_keep_source_lines_and_layer_precedence_including_host_only_remerges() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let base = tmp.path();
    let user = base.join("user.toml");
    write(
        &user,
        "[permissions]\nmode='base'\n[profiles.'fast.v1'.permissions]\nmode='user-fast'\nextra=true\n[profiles.other.permissions]\nmode='user-other'\n",
    );
    write(
        &project_file(base),
        "[permissions]\nmode='project'\n[profiles.'fast.v1'.permissions]\nmode='project-fast'\n",
    );
    let loader = Loader::new()
        .project_root(&config_root(base))
        .user_file(&user);
    let selected = loader
        .clone()
        .env([("VERONA_PROFILE", "fast.v1")])
        .load()
        .unwrap();
    let mode = key("permissions.mode");
    assert_eq!(selected.get(&mode).unwrap().as_str(), Some("project-fast"));
    assert!(selected.get(&key("profiles")).is_none());
    let provenance = selected.provenance(&mode).unwrap();
    assert_eq!(provenance.effective.layer, Layer::Project);
    assert!(
        matches!(provenance.effective.origin,Origin::File {location:Some(at),..} if at.line==4)
    );
    let host = Config::from_layers(
        selected.schema().clone(),
        selected
            .layers()
            .iter()
            .filter(|layer| layer.layer() != Layer::Project)
            .cloned()
            .collect(),
    )
    .unwrap();
    assert_eq!(host.get(&mode).unwrap().as_str(), Some("user-fast"));
    assert_eq!(
        loader
            .clone()
            .profile("other")
            .load()
            .unwrap()
            .get(&mode)
            .unwrap()
            .as_str(),
        Some("project")
    );
    assert_eq!(
        loader
            .clone()
            .profile("fast.v1")
            .env([("VERONA_PROFILE", "other")])
            .flag("permissions.mode=flag")
            .load()
            .unwrap()
            .get(&mode)
            .unwrap()
            .as_str(),
        Some("flag")
    );
    assert_eq!(
        loader
            .clone()
            .profile("absent")
            .flag("profile=fast.v1")
            .load()
            .unwrap()
            .get(&mode)
            .unwrap()
            .as_str(),
        Some("project-fast")
    );
    assert!(
        loader
            .clone()
            .profile("typo")
            .load()
            .unwrap_err()
            .to_string()
            .contains("unknown configuration profile")
    );
    write(&user, "[profiles]\nbroken=1\n");
    let err = loader.load().unwrap_err().to_string();
    assert!(err.contains("profiles.broken") && err.contains("user.toml:2:"));
}

/// A profile holds whole sections, and a missing brace turns it into one string
/// (#1267).
#[test]
fn an_invalid_profile_is_reported_without_the_override_value() {
    let unclosed = "{lsp={servers={x={settings={token='sentinel'}}}}";
    for (at, value, message) in [
        ("profiles", unclosed, "expected a table of named profiles"),
        ("profiles.p", unclosed, "expected a profile table"),
        ("profiles.p", "['sentinel']", "expected a profile table"),
        (
            "profiles.p.profiles",
            "sentinel",
            "a profile cannot define nested profiles",
        ),
    ] {
        let variable = format!("VERONA_{}", at.replace('.', "__").to_uppercase());
        for (loader, source) in [
            (
                Loader::new().flag(format!("{at}={value}")),
                "command-line overrides (flags layer)".to_owned(),
            ),
            (
                Loader::new().env([(variable.as_str(), value)]),
                format!("environment variable {variable} (env layer)"),
            ),
        ] {
            let error = loader.load().unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{source}: key `{at}`: {message}")
            );
            assert!(!format!("{error:?}").contains("sentinel"), "{error:?}");
        }
    }
}

/// A table that lacks a brace is a string, and so a profile's name.
#[test]
fn an_unknown_profile_is_named_only_if_the_text_looks_like_a_name() {
    let env = |value: &str| Loader::new().env([("VERONA_PROFILE", value)]);
    let flag = |value: &str| Loader::new().flag(format!("profile={value}"));
    let host = |value: &str| Loader::new().profile(value);
    for (name, shown) in [
        ("fats", "fats"),
        ("fast-2_b", "fast-2_b"),
        ("fast.v1", "'fast.v1'"),
        ("my fats", "'my fats'"),
        ("büro", "'büro'"),
    ] {
        for loader in [flag(name), env(name), host(name)] {
            let error = loader.load().unwrap_err();
            let expected = format!("key `profiles.{shown}`: unknown configuration profile");
            assert_eq!(error.to_string().replace('"', "'"), expected);
            assert_eq!(error.without_paths(), error.to_string());
        }
    }
    let message = "key `profile`: unknown configuration profile. The value is left out, \
                   because it can hold more than a name";
    for value in [
        "{mcp={servers={x={env={T='sentinel'}}}}",
        "mcp={servers={x={env={T='sentinel'}}}}",
        " {T='sentinel'",
        "[{T='sentinel'}",
        "T='sentinel'}",
        "T: sentinel",
        "work\nsentinel",
        "https://sentinel@example.invalid",
        "/home/sentinel",
    ] {
        for (loader, source) in [
            (flag(value), "command-line overrides (flags layer): "),
            (
                env(value),
                "environment variable VERONA_PROFILE (env layer): ",
            ),
            (host(value), ""),
        ] {
            let error = loader.load().unwrap_err();
            assert_eq!(error.to_string(), format!("{source}{message}"));
            assert_eq!(error.without_paths(), error.to_string());
            assert!(!format!("{error:?}").contains("sentinel"), "{error:?}");
        }
    }
}

/// The rule for an error is no rule for a name.
#[test]
fn a_defined_profile_can_have_any_name() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let user = tmp.path().join("user.toml");
    for name in ["team/eu: a=b", "{x", "[x]", "a@b", "a\nb", "it's"] {
        let quoted = KeyPath::new([name]).to_string();
        write(&user, &format!("[profiles.{quoted}.sample]\nvalue=1\n"));
        let loader = Loader::new().user_file(&user);
        for loader in [
            loader.clone().env([("VERONA_PROFILE", name)]),
            loader.clone().profile(name),
            loader.flag(format!("profile={quoted}")),
        ] {
            let config = loader.load().unwrap();
            assert_eq!(config.selected_profile(), Some(name));
            assert_eq!(config.get(&key("sample.value")), Some(&1.into()));
        }
    }
}

#[test]
fn a_file_can_appear_be_replaced_go_invalid_recover_and_disappear() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let path = project_file(dir);
    let loader = Loader::new()
        .project_root(&config_root(dir))
        .defaults(toml::toml! {[sample] masked=0})
        .flag("sample.masked=9");
    let mut watch = ConfigWatcher::new(loader).unwrap();
    assert!(watch.poll().unwrap().is_none());
    fs::write(&path, "[sample]\na=1\nb=[{ x=nan }]\nmasked=2\n").unwrap();
    assert_eq!(
        watch.poll().unwrap().unwrap().effective_keys,
        [key("sample.a"), key("sample.b")]
    );
    assert!(watch.poll().unwrap().is_none());
    fs::write(&path, "# comment\n[sample]\na=1\nb=[{ x=nan }]\nmasked=3\n").unwrap();
    let masked = watch.poll().unwrap().unwrap();
    assert_eq!(masked.keys, [key("sample.masked")]);
    assert_eq!(masked.effective_keys, Vec::<KeyPath>::new());
    fs::write(
        dir.join("atomic"),
        "[sample]\na=2\nb=[{ x=nan }]\nmasked=3\n",
    )
    .unwrap();
    fs::rename(dir.join("atomic"), &path).unwrap();
    assert_eq!(
        watch.poll().unwrap().unwrap().effective_keys,
        [key("sample.a")]
    );
    fs::write(&path, "[invalid").unwrap();
    let diagnostic = watch.poll().unwrap_err().to_string();
    assert!(watch.poll().unwrap().is_none());
    fs::write(local_file(dir), "# unrelated edit").unwrap();
    assert!(watch.poll().unwrap().is_none());
    // A valid edit, even a semantic no-op, re-arms the original diagnostic.
    fs::write(&path, "[sample]\na=2\nb=[{ x=nan }]\nmasked=3\n").unwrap();
    assert!(watch.poll().unwrap().is_none());
    fs::write(&path, "[invalid").unwrap();
    assert_eq!(watch.poll().unwrap_err().to_string(), diagnostic);
    assert_eq!(
        watch.current().get(&key("sample.a")).unwrap().as_integer(),
        Some(2)
    );
    fs::write(&path, "[sample.a]\nnested=true\n").unwrap();
    assert_eq!(
        watch.poll().unwrap().unwrap().effective_keys,
        [key("sample.a"), key("sample.a.nested"), key("sample.b")]
    );
    fs::write(local_file(dir), "[sample.a]\nnested=true\n").unwrap();
    assert_eq!(
        watch.poll().unwrap().unwrap().effective_keys,
        [key("sample.a.nested")]
    );
    fs::remove_file(&path).unwrap();
    let shadowed = watch.poll().unwrap().unwrap();
    assert_eq!(shadowed.keys, [key("sample.a.nested")]);
    assert_eq!(shadowed.effective_keys, Vec::<KeyPath>::new());
    fs::remove_file(local_file(dir)).unwrap();
    assert_eq!(
        watch.poll().unwrap().unwrap().effective_keys,
        [key("sample.a.nested")]
    );
}

#[test]
fn restoring_an_empty_table_reports_both_the_table_and_removed_child() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let path = project_file(dir);
    fs::write(&path, "[sample]\nchild=1\n").unwrap();
    let mut watch = ConfigWatcher::new(
        Loader::new()
            .defaults(toml::toml! {[sample]})
            .project_root(&config_root(dir)),
    )
    .unwrap();
    fs::remove_file(path).unwrap();
    let event = watch.poll().unwrap().unwrap();
    assert_eq!(event.keys, [key("sample"), key("sample.child")]);
    assert_eq!(event.effective_keys, event.keys);
}

#[test]
fn filtered_remerges_preserve_intermediate_scalar_replacements_and_their_provenance() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let user = dir.join("user.toml");
    let personal = dir.join("personal.toml");
    fs::write(&user, "[credentials.anthropic]\nhelper=['fixture']\n").unwrap();
    fs::write(
        project_file(dir),
        "[credentials.anthropic]\nproject_only=true\n",
    )
    .unwrap();
    fs::write(
        &personal,
        "credentials=0\n[profiles.safe.credentials.anthropic]\nkey_file='key.fixture'\n",
    )
    .unwrap();
    let config = Loader::new()
        .project_root(&config_root(dir))
        .user_file(user)
        .personal_file(&personal)
        .profile("safe")
        .load()
        .unwrap();
    let host = Config::from_layers(
        config.schema().clone(),
        config
            .layers()
            .iter()
            .filter(|l| l.layer() != Layer::Project)
            .cloned()
            .collect(),
    )
    .unwrap();
    let again = Config::from_layers(host.schema().clone(), host.layers().to_vec()).unwrap();
    for selected in [&config, &host, &again] {
        assert!(selected.get(&key("credentials.anthropic.helper")).is_none());
        assert!(
            selected
                .get(&key("credentials.anthropic.project_only"))
                .is_none()
        );
        let keyfile = key("credentials.anthropic.key_file");
        assert_eq!(
            selected.get(&keyfile).unwrap().as_str(),
            Some("key.fixture")
        );
        assert_eq!(selected.provenance(&keyfile), config.provenance(&keyfile));
    }

    let mut watcher = ConfigWatcher::new(
        Loader::new()
            .project_root(&config_root(dir))
            .personal_file(&personal)
            .profile("safe"),
    )
    .unwrap();
    // The personal profile's effective table stays the same. Removing its
    // ordinary scalar allows values from lower layers to become visible.
    fs::write(
        personal,
        "[profiles.safe.credentials.anthropic]\nkey_file='key.fixture'\n",
    )
    .unwrap();
    let event = watcher.poll().unwrap().unwrap();
    assert!(event.keys.contains(&key("credentials")));
    assert!(
        event
            .effective_keys
            .contains(&key("credentials.anthropic.project_only"))
    );
}

proptest! {
    #[test]
    fn retained_layers_reproduce_values_and_sources_across_shape_changes(
        lower in 0u8..5, base in 0u8..5, overlay in 0u8..5
    ) {
        fn shape(kind:u8)->&'static str {
            match kind {0=>"9",1=>"[1,2]",2=>"{ x=1 }",3=>"{ y=2 }",_=>"{ nested={ flag=true } }"}
        }
        let defaults:toml::Table=format!("sample={}",shape(lower)).parse().expect("valid defaults");
        let config=Loader::new().defaults(defaults)
            .flag(format!("sample={}",shape(base)))
            .flag(format!("profiles.fast.sample={}",shape(overlay)))
            .profile("fast").load().unwrap();
        let rebuilt=Config::from_layers(config.schema().clone(),config.layers().to_vec()).unwrap();
        prop_assert_eq!(rebuilt.values(),config.values());
        let root=KeyPath::root();
        prop_assert!(rebuilt.provenance_under(&root).eq(config.provenance_under(&root)));
    }

    #[test]
    fn effective_profile_values_agree_with_overlay_then_env_then_flags(
        base in any::<i16>(), overlay in prop::option::of(any::<i16>()), env in prop::option::of(any::<i16>()),
        flag in prop::option::of(any::<i16>()), active in any::<bool>()
    ){
        let mut defaults = toml::toml!{[sample] value=0 [profiles.fast.sample] active=true};
        defaults["sample"].as_table_mut().unwrap().insert("value".into(),i64::from(base).into());
        if let Some(n)=overlay {defaults["profiles"].as_table_mut().unwrap()["fast"].as_table_mut().unwrap()["sample"].as_table_mut().unwrap().insert("value".into(),i64::from(n).into());}
        let mut loader=Loader::new().defaults(defaults);
        if active{loader=loader.profile("fast");}
        if let Some(n)=env{loader=loader.env([("VERONA_SAMPLE__VALUE",n.to_string())]);}
        if let Some(n)=flag{loader=loader.flag(format!("sample.value={n}"));}
        let expected=flag.or(env).or(if active{overlay}else{None}).unwrap_or(base);
        let cfg=loader.load().unwrap();
        prop_assert_eq!(cfg.get(&key("sample.value")).unwrap().as_integer(),Some(i64::from(expected)));
        prop_assert!(cfg.get(&key("profiles")).is_none());
    }
}
