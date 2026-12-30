//! Messages that quote a file, a variable or an argument show its control
//! characters as escapes (#1254).

#![cfg(test)]

use std::io;

use serde::Deserialize;
use serde::de::Error as _;
use verona_config::layer::{KeyPath, Layer, LayerData, Location, Origin, Source};
use verona_config::load::{Config, ConfigError, Loader, Warning, WarningKind};
use verona_config::schema::{PERMISSIONS, SANDBOX, Schema};

/// Clears the screen in two ways, reverses the text after it and forges a
/// line. The first and last letters are ordinary text.
const HOSTILE: &str = "é\u{1b}[2J\u{9b}2J\u{202e}\u{7f}\rü\nok ñ";
const SHOWN: &str = r"é\u001B[2J\u009B2J\u202E\u007F\rü\nok ñ";

/// Something that quotes a text, and how it shows that text at `{}`.
type Case<T> = (fn(&str) -> T, &'static str);

/// Checks a message for `text`, and the same message for ordinary text.
fn check(message: impl Fn(&str) -> String, expected: &str) {
    assert_eq!(message(HOSTILE), expected.replace("{}", SHOWN));
    assert_eq!(message("é ü"), expected.replace("{}", "é ü"));
}

fn source(origin: Origin) -> Source {
    Source {
        layer: Layer::Project,
        origin,
    }
}

#[test]
fn every_error_and_source_escapes_the_text_it_quotes() {
    let errors: [Case<ConfigError>; 4] = [
        (
            |text| ConfigError::Io {
                layer: Layer::User,
                path: text.into(),
                source: io::ErrorKind::PermissionDenied.into(),
            },
            "could not read {}",
        ),
        (
            |text| ConfigError::Parse {
                layer: Layer::User,
                path: text.into(),
                location: Location { line: 2, column: 1 },
                message: "expected a value".into(),
            },
            "{}:2:1: expected a value",
        ),
        (
            |text| ConfigError::InvalidOverride {
                text: text.into(),
                message: "expected `key=value`".into(),
            },
            "invalid override `{}`: expected `key=value`",
        ),
        (
            |text| ConfigError::InvalidKey {
                text: text.into(),
                message: "expected a key".into(),
            },
            "invalid key `{}`: expected a key",
        ),
    ];
    for (error, expected) in errors {
        check(|text| error(text).to_string(), expected);
    }
    let origins: [Case<Origin>; 4] = [
        (
            |text| Origin::File {
                path: text.into(),
                location: Some(Location { line: 2, column: 1 }),
            },
            "{}:2:1",
        ),
        (
            |text| Origin::File {
                path: text.into(),
                location: None,
            },
            "{}",
        ),
        (
            |text| Origin::Env { var: text.into() },
            "environment variable {}",
        ),
        (
            |text| Origin::Flag { text: text.into() },
            "command-line override `{}`",
        ),
    ];
    for (origin, shown) in origins {
        check(
            |text| {
                let error = ConfigError::Invalid {
                    key: KeyPath::new(["a", text]),
                    at: Some(source(origin(text))),
                    message: "expected a table".into(),
                    quotes_value: false,
                };
                error.to_string()
            },
            &format!("{shown} (project layer): key `a.\"{{}}\"`: expected a table"),
        );
    }
    // A message can have a layout. Its line breaks and tabs stay.
    let message = || "one\n\ttwo\u{9b}".to_owned();
    for error in [
        ConfigError::Parse {
            layer: Layer::User,
            path: "a".into(),
            location: Location { line: 2, column: 1 },
            message: message(),
        },
        ConfigError::InvalidOverride {
            text: "a".into(),
            message: message(),
        },
        ConfigError::InvalidKey {
            text: "a".into(),
            message: message(),
        },
        ConfigError::Invalid {
            key: KeyPath::new(["a"]),
            at: None,
            message: message().into(),
            quotes_value: false,
        },
    ] {
        let error = error.to_string();
        assert!(error.ends_with(": one\n\ttwo\\u009B"), "{error}");
    }
}

#[test]
fn every_warning_escapes_the_text_it_quotes() {
    let warning = |kind, path: &str| {
        let origin = Origin::File {
            path: path.into(),
            location: None,
        };
        let source = source(origin);
        Warning { kind, source }.to_string()
    };
    check(
        |text| {
            let key = KeyPath::new([text]);
            warning(WarningKind::UnknownKey { key }, text)
        },
        "{} (project layer): unknown configuration key `\"{}\"`",
    );
    check(
        |text| {
            let kind = WarningKind::IgnoredEnvVar {
                var: text.into(),
                reason: "it has no key".into(),
            };
            warning(kind, "file")
        },
        "ignored environment variable {}: it has no key",
    );
    check(
        |text| warning(WarningKind::HostOnlySection { section: SANDBOX }, text),
        "{} (project layer): host-only section [sandbox] is ignored in the project file; \
         set it in the user or personal configuration file",
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    #[serde(rename = "mode")]
    _mode: Option<Mode>,
    #[serde(default, rename = "pattern", deserialize_with = "pattern")]
    _pattern: (),
    #[serde(default, rename = "list")]
    _list: Vec<Item>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    #[serde(rename = "mode")]
    _mode: Mode,
}

#[derive(Debug, Deserialize)]
enum Mode {
    One,
}

/// Fails as a regular expression does, with an excerpt on lines of its own.
fn pattern<'de, D: serde::Deserializer<'de>>(de: D) -> Result<(), D::Error> {
    let text = String::deserialize(de)?;
    Err(D::Error::custom(format!("parse error:\n    {text}\n    ^")))
}

fn section_error(config: &Config) -> String {
    config
        .section::<Section>(&PERMISSIONS)
        .expect_err("the section is invalid")
        .to_string()
}

fn project(text: &str) -> Config {
    let file = LayerData::from_toml(Layer::Project, "p.toml", text).expect("TOML");
    Config::from_layers(Schema::builtin(), vec![file]).expect("loads")
}

#[test]
fn a_deserializer_message_escapes_the_key_or_value_that_it_quotes() {
    // TOML spells the escapes as the message does, except these two.
    let toml = SHOWN
        .replace(r"\u009B", "\u{9b}")
        .replace(r"\u202E", "\u{202e}");
    let error = section_error(&project(&format!("[permissions]\n\"{toml}\" = 1\n")));
    assert_eq!(
        error,
        format!(
            "p.toml:2:1 (project layer): key `permissions.\"{SHOWN}\"`: \
             unknown field `{SHOWN}`, expected one of `mode`, `pattern`, `list`"
        )
    );
    let error = section_error(&project(&format!("[permissions]\nmode = \"{toml}\"\n")));
    assert_eq!(
        error,
        format!(
            "p.toml:2:1 (project layer): key `permissions.mode`: \
             unknown variant `{SHOWN}`, expected `One`"
        )
    );
    // In a list of tables, the error names the list, so the line break is
    // further inside the value at fault.
    for (item, message) in [
        (
            format!("{{ mode = \"{toml}\" }}"),
            format!("unknown variant `{SHOWN}`, expected `One`"),
        ),
        (
            format!("{{ \"{toml}\" = 1 }}"),
            format!("unknown field `{SHOWN}`, expected `mode`"),
        ),
    ] {
        let error = section_error(&project(&format!("[permissions]\nlist = [{item}]\n")));
        assert_eq!(
            error,
            format!("p.toml:2:1 (project layer): key `permissions.list`: {message}")
        );
    }
    assert_eq!(
        section_error(&project("[permissions]\n\"é\" = 1\n")),
        "p.toml:2:1 (project layer): key `permissions.\"é\"`: \
         unknown field `é`, expected one of `mode`, `pattern`, `list`"
    );
}

#[test]
fn the_line_breaks_of_a_deserializer_stay_unless_the_file_has_its_own() {
    let error =
        |value: &str| section_error(&project(&format!("[permissions]\npattern = {value}\n")));
    let start = "p.toml:2:1 (project layer): key `permissions.pattern`: parse error:";
    assert_eq!(error("'(é'"), format!("{start}\n    (é\n    ^"));
    assert_eq!(
        error("\"(\u{9b}\""),
        format!("{start}\n    (\\u009B\n    ^")
    );
    assert_eq!(error(r#""(\nok""#), format!(r"{start}\n    (\nok\n    ^"));
}

#[test]
fn a_variable_and_an_argument_are_escaped_too() {
    let config = Loader::new()
        .env([
            ("VERONA_A\u{9b}\u{202e}é", "1"),
            ("VERONA_B\u{9b}____C", "1"),
        ])
        .flag("\"c\\u001B\u{9b}é\"=1")
        .load()
        .expect("loads");
    let warnings: Vec<_> = config.warnings().iter().map(ToString::to_string).collect();
    assert_eq!(
        warnings,
        [
            r"ignored environment variable VERONA_B\u009B____C: the name has an empty key segment",
            "environment variable VERONA_A\\u009B\\u202Eé (env layer): \
             unknown configuration key `\"a\\u009B\\u202Eé\"`",
            r#"command-line overrides (flags layer): unknown configuration key `"c\u001B\u009Bé"`"#,
        ]
    );
    // An error about a wrong value names the argument that sets it.
    let config = Loader::new().flag("permissions.mode=\u{9b}é\n").load();
    assert_eq!(
        section_error(&config.expect("loads")),
        "command-line override `permissions.mode=\\u009Bé\\n` (flags layer): \
         key `permissions.mode`: unknown variant `\\u009Bé\\n`, expected `One`"
    );
    let error = Loader::new().flag("\u{9b}é").load().expect_err("no key");
    assert_eq!(
        error.to_string(),
        r"invalid override `\u009Bé`: expected `key=value`"
    );
}

/// A path and a wrong value that no reader outside of the host may get.
const SECRET: &str = "/home/ada/fixture-secret";

#[test]
fn a_reader_outside_of_the_host_gets_the_kind_of_a_file_and_no_path() {
    let location = Location { line: 2, column: 5 };
    let file = |location| Origin::File {
        path: SECRET.into(),
        location,
    };
    for (layer, origin, expected) in [
        (
            Layer::User,
            file(Some(location)),
            "the user configuration file, line 2, column 5",
        ),
        (Layer::Project, file(None), "the project configuration file"),
        (
            Layer::Personal,
            file(None),
            "the personal configuration file",
        ),
        (
            Layer::Local,
            file(None),
            "the checkout-local configuration file",
        ),
        (
            Layer::Env,
            Origin::Env {
                var: "VERONA_A".into(),
            },
            "environment variable VERONA_A (env layer)",
        ),
        (
            Layer::Flags,
            Origin::Flag {
                text: format!("a={SECRET}"),
            },
            "command-line overrides (flags layer)",
        ),
    ] {
        let source = Source { layer, origin };
        assert_eq!(source.without_path(), expected);
    }
}

#[test]
fn a_reader_outside_of_the_host_gets_an_error_without_a_path_or_a_value() {
    let location = Location { line: 2, column: 5 };
    let file = Origin::File {
        path: SECRET.into(),
        location: Some(location),
    };
    let invalid = |message: &str, quotes_value| ConfigError::Invalid {
        key: KeyPath::new(["a", "b"]),
        at: Some(source(file.clone())),
        message: message.into(),
        quotes_value,
    };
    let quoted = format!("invalid type: string \"{SECRET}\", expected a boolean");
    let place = "the project configuration file, line 2, column 5: key `a.b`";
    for (error, expected) in [
        (
            ConfigError::Io {
                layer: Layer::User,
                path: SECRET.into(),
                source: io::ErrorKind::PermissionDenied.into(),
            },
            "could not read the user configuration file".to_owned(),
        ),
        (
            ConfigError::Parse {
                layer: Layer::Personal,
                path: SECRET.into(),
                location,
                message: "unclosed table".into(),
            },
            "the personal configuration file, line 2, column 5: unclosed table".into(),
        ),
        (
            ConfigError::InvalidOverride {
                text: SECRET.into(),
                message: SECRET.into(),
            },
            "invalid command-line override".into(),
        ),
        (
            ConfigError::InvalidKey {
                text: SECRET.into(),
                message: SECRET.into(),
            },
            "invalid configuration key".into(),
        ),
        (
            invalid(&quoted, true),
            format!("{place}: invalid value, expected a boolean"),
        ),
        (
            invalid(&format!("cannot use {SECRET}"), true),
            format!("{place}: invalid value"),
        ),
        (
            invalid(&format!("cannot use {SECRET}"), false).quoting_value(),
            format!("{place}: invalid value"),
        ),
        (
            invalid("missing field `c`", true),
            format!("{place}: missing field `c`"),
        ),
        // The words of a reader that quotes no value stay.
        (
            invalid("expected `5m` or `1h`", false),
            format!("{place}: expected `5m` or `1h`"),
        ),
        (
            invalid(&quoted, true).redact_value("check the type"),
            format!("{place}: check the type"),
        ),
    ] {
        assert!(format!("{error} {error:?}").contains(SECRET));
        assert_eq!(error.without_paths(), expected);
    }
}

#[test]
fn an_error_of_the_storage_paths_has_a_text_without_them() {
    use verona_config::paths::PathsError;
    let path = || SECRET.into();
    for (error, expected) in [
        (
            PathsError::Io {
                action: "read Git metadata",
                path: path(),
                source: io::ErrorKind::PermissionDenied.into(),
            },
            "cannot read Git metadata",
        ),
        (
            PathsError::RelativeHome(path()),
            "VERONA_HOME must be an absolute path",
        ),
    ] {
        assert!(error.to_string().contains(SECRET));
        assert_eq!(error.without_paths(), expected);
    }
}
