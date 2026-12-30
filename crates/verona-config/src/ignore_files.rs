//! The lists of ignore files in `[visibility]` and `[checkpoints]` (#869).
//!
//! An ignore file holds gitignore patterns. The files that
//! `visibility.ignore_files` names hide paths from the model, and the files
//! that `checkpoints.ignore_files` names keep paths out of file checkpoints.
//! Each list holds only `.veronaignore` until someone configures it, so one
//! file serves both, and a file named in both lists shares its patterns.
//! `verona-tools-fs` applies the first list and `verona-checkpoint` the
//! second.
//!
//! # Rules
//!
//! These lists do not follow the loader's merge rules, by which a higher layer
//! replaces an array. A checkout must not be able to take a file off a list
//! that protects the person who opened it. So, from the lowest layer to the
//! highest:
//!
//! - a list in a host layer (the ones [`Config::host_settings`] keeps)
//!   replaces the list so far, and can be empty;
//! - a list in the project file or the checkout-local file only adds to it,
//!   whether or not the checkout is trusted.
//!
//! Each file on a list counts by itself. A path is hidden, or left out, when
//! any one of them says so, so a file that a checkout adds cannot take back
//! what another one excludes.
//!
//! A layer lists at most 16 files. The tools name each file to the model in
//! every request, and a checkout that nobody trusts can list some.

use serde::Deserialize;
use verona_types::IgnoreFileName;

use crate::load::{Config, ConfigError, is_host_layer};
use crate::schema::{CHECKPOINTS, SectionSpec, VISIBILITY};

/// The most files that one layer can list.
const MAX_FILES: usize = 16;

/// What one layer sets in either section.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lists {
    ignore_files: Option<Files>,
}

/// The files that one layer lists, at most [`MAX_FILES`].
#[derive(Deserialize)]
#[serde(try_from = "Vec<IgnoreFileName>")]
struct Files(Vec<IgnoreFileName>);

impl TryFrom<Vec<IgnoreFileName>> for Files {
    type Error = TooManyFiles;

    fn try_from(names: Vec<IgnoreFileName>) -> Result<Self, Self::Error> {
        if names.len() <= MAX_FILES {
            Ok(Self(names))
        } else {
            Err(TooManyFiles(names.len()))
        }
    }
}

/// A list with more than [`MAX_FILES`] files.
#[derive(Debug, thiserror::Error)]
#[error("{0} ignore files are too many: list at most {MAX_FILES}")]
struct TooManyFiles(usize);

/// The ignore files that hide paths from the model, from `[visibility]`.
///
/// ```
/// use verona_config::{ignore_files, load::Loader};
///
/// let config = Loader::new()
///     .flag("visibility.ignore_files=['.aiexclude']")
///     .load()?;
/// assert_eq!(ignore_files::visibility(&config)?[0].as_str(), ".aiexclude");
/// // The two lists are independent.
/// assert_eq!(ignore_files::checkpoints(&config)?[0].as_str(), ".veronaignore");
/// # Ok::<(), verona_config::load::ConfigError>(())
/// ```
///
/// # Errors
///
/// [`ConfigError::Invalid`] for an unknown key in the section, or a value
/// that is not a list of at most 16 file names, in any layer.
pub fn visibility(config: &Config) -> Result<Vec<IgnoreFileName>, ConfigError> {
    list(config, &VISIBILITY)
}

/// The ignore files that keep paths out of file checkpoints, from
/// `[checkpoints]`. A library host passes them to its checkpoint store. No
/// `verona` command takes file checkpoints yet.
///
/// # Errors
///
/// As for [`visibility`].
pub fn checkpoints(config: &Config) -> Result<Vec<IgnoreFileName>, ConfigError> {
    list(config, &CHECKPOINTS)
}

fn list(
    config: &Config,
    section: &'static SectionSpec,
) -> Result<Vec<IgnoreFileName>, ConfigError> {
    let mut files = vec![IgnoreFileName::default()];
    for layer in config.layers() {
        // The layer by itself, so that an error names the file that is wrong
        // and not a higher one that sets the same key.
        let alone = Config::from_layers(config.schema().clone(), vec![layer.clone()])?;
        let Some(Lists {
            ignore_files: Some(Files(names)),
        }) = alone.section(section)?
        else {
            continue;
        };
        if is_host_layer(layer.layer()) {
            files.clear();
        }
        for name in names {
            if !files.contains(&name) {
                files.push(name);
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::{Layer, LayerData};
    use crate::schema::Schema;

    /// Both lists, when `layers` sets each one to a TOML value.
    fn read(layers: &[(Layer, &str)]) -> Result<[Vec<String>; 2], ConfigError> {
        let config = |section: &SectionSpec| {
            let layers = layers.iter().map(|(layer, list)| {
                let text = format!("[{}]\nignore_files = {list}\n", section.name);
                LayerData::from_toml(*layer, format!("{layer}.toml"), &text).expect("TOML")
            });
            Config::from_layers(Schema::builtin(), layers.collect())
        };
        let text = |names: Vec<IgnoreFileName>| names.into_iter().map(String::from).collect();
        Ok([
            text(visibility(&config(&VISIBILITY)?)?),
            text(checkpoints(&config(&CHECKPOINTS)?)?),
        ])
    }

    fn assert_lists(layers: &[(Layer, &str)], expected: &[&str]) {
        for list in read(layers).expect("valid") {
            assert_eq!(list, expected, "{layers:?}");
        }
    }

    #[test]
    fn both_lists_hold_the_one_file_until_someone_sets_them() {
        assert_lists(&[], &[".veronaignore"]);
    }

    #[test]
    fn a_checkout_can_add_a_file_but_not_remove_one() {
        for checkout in [Layer::Project, Layer::Local] {
            assert_lists(&[(checkout, "[]")], &[".veronaignore"]);
            assert_lists(
                &[(checkout, "['.aiexclude', '.veronaignore']")],
                &[".veronaignore", ".aiexclude"],
            );
            // Nor one that the person listed, in a file below it.
            assert_lists(
                &[(Layer::User, "['.private']"), (checkout, "['.aiexclude']")],
                &[".private", ".aiexclude"],
            );
        }
        assert_lists(
            &[(Layer::Project, "['.one']"), (Layer::Local, "['.two']")],
            &[".veronaignore", ".one", ".two"],
        );
    }

    #[test]
    fn the_persons_own_settings_replace_the_list_so_far() {
        for own in Layer::ALL.into_iter().filter(|layer| is_host_layer(*layer)) {
            assert_lists(&[(own, "[]")], &[]);
            assert_lists(&[(own, "['.mine', '.mine']")], &[".mine"]);
        }
        // The layers above the project file can drop what it adds.
        let project = (Layer::Project, "['.aiexclude']");
        assert_lists(&[(Layer::User, "[]"), project], &[".aiexclude"]);
        for own in [Layer::Personal, Layer::Env, Layer::Flags] {
            assert_lists(&[project, (own, "[]")], &[]);
        }
    }

    #[test]
    fn a_layer_lists_a_bounded_number_of_files() {
        let list = |count: usize| {
            let names: Vec<_> = (0..count).map(|n| format!("'.ignore-{n}'")).collect();
            format!("[{}]", names.join(", "))
        };
        let most = read(&[(Layer::Project, &list(MAX_FILES))]).expect("valid");
        assert_eq!(most.map(|files| files.len()), [MAX_FILES + 1; 2]);
        let error = read(&[(Layer::Project, &list(MAX_FILES + 1))]).expect_err("refused");
        assert_eq!(
            error.to_string(),
            "project.toml:2:1 (project layer): key `visibility.ignore_files`: 17 ignore files are \
             too many: list at most 16"
        );
    }

    #[test]
    fn an_error_names_the_layer_that_is_wrong() {
        let user = (Layer::User, "['.mine']");
        for wrong in ["['../outside']", "'.veronaignore'", "[1]"] {
            // The user's valid list has the higher layer, or the lower one.
            for layers in [
                [(Layer::Project, wrong), (Layer::Personal, "[]")],
                [user, (Layer::Project, wrong)],
            ] {
                let error = read(&layers).expect_err("refused").to_string();
                assert!(
                    error.starts_with(
                        "project.toml:2:1 (project layer): key `visibility.ignore_files`: "
                    ),
                    "{error}"
                );
            }
        }
        for section in [&VISIBILITY, &CHECKPOINTS] {
            let key = format!("{}.ignore_file=['.aiexclude']", section.name);
            let config = crate::load::Loader::new().flag(key).load().expect("loads");
            let error = list(&config, section).expect_err("refused").to_string();
            assert!(error.contains("unknown field `ignore_file`"), "{error}");
        }
    }
}
