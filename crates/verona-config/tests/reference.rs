//! The configuration reference lists the built-in names, owners, scopes and
//! descriptions from the same registry used by the loader (#147).

#![expect(
    clippy::disallowed_methods,
    reason = "VERONA_UPDATE_CONFIG_REFERENCE rewrites the checked-in reference"
)]

use std::fmt::Write;
use std::path::Path;

use verona_config::schema::{Schema, SectionScope};

#[test]
fn reference_matches_the_registered_sections() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md");
    let page = std::fs::read_to_string(&path).unwrap();
    let begin = "<!-- BEGIN generated configuration sections -->";
    let end = "<!-- END generated configuration sections -->";
    let (before, section) = page.split_once(begin).expect("start of section table");
    let (_, after) = section.split_once(end).expect("end of section table");
    let mut table = String::from(
        "| TOML section | Owning crate | Layers | Purpose |\n| --- | --- | --- | --- |\n",
    );
    for section in Schema::builtin().sections() {
        let scope = match section.scope {
            SectionScope::Any => "All",
            SectionScope::HostOnly => "Host only",
        };
        writeln!(
            table,
            "| `[{}]` | `{}` | {scope} | {} |",
            section.name, section.owner, section.summary
        )
        .unwrap();
    }
    let expected = format!("{before}{begin}\n\n{table}\n{end}{after}");
    if std::env::var("VERONA_UPDATE_CONFIG_REFERENCE").as_deref() == Ok("1") {
        std::fs::write(path, expected).unwrap();
    } else {
        assert_eq!(
            page, expected,
            "regenerate the page with just config-reference"
        );
    }
}
