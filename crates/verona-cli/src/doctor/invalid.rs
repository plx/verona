//! A failed check for each setting that no session can start with (#1465).

use super::Report;
use crate::settings::{
    RulePlace,
    offline::{Failure, SETTINGS, Setting, Views},
};
use verona_config::{
    layer::{KeyPath, Source},
    load::ConfigError,
    schema::PERMISSIONS,
};
use verona_core::decisions::ConsultationError;
use verona_lsp::registry::RegistryError;
use verona_roles::config::RolesConfigError;
use verona_skills::grants::SkillGrantsError;

/// Reads each setting in the list. Every invalid one gets a check, so one
/// problem does not hide the next.
pub(super) fn check(report: &mut Report, views: &Views<'_>) {
    for setting in SETTINGS {
        if let Some(failure) = &setting.doctor
            && let Err(error) = (setting.read)(views)
        {
            failed(report, &error, failure, Some(setting));
        }
    }
}

/// Adds the failed check for `error`, from the reader of `setting` or from other
/// code that needs the settings.
///
/// A reader can need the section of another entry. The check is then the one of
/// that entry, which has the right advice, and an error about a value that the
/// report has already adds nothing.
pub(super) fn failed(
    report: &mut Report,
    error: &anyhow::Error,
    failure: &Failure,
    setting: Option<&Setting>,
) {
    let Some(fault) = at_fault(error) else {
        let message = if failure.shows_error {
            format!("{error:#}")
        } else {
            format!("The {} settings are not valid.", failure.name)
        };
        report.failed(failure.name, message, failure.fix);
        return;
    };
    if report.reported.contains(&fault) {
        return;
    }
    let (key, at) = &fault;
    let own = setting.is_some_and(|setting| setting.owns(key));
    let (failure, message) = if own && failure.shows_error {
        (failure, format!("{error:#}"))
    } else {
        let owner = SETTINGS
            .iter()
            .filter(|setting| !own && setting.owns(key))
            .find_map(|setting| setting.doctor.as_ref());
        (owner.unwrap_or(failure), name(key, at.as_ref()))
    };
    report.failed(failure.name, message, failure.fix);
    report.reported.push(fault);
}

/// Names a setting and where it is set, without the reason, which can quote the
/// value.
pub(super) fn name(key: &KeyPath, at: Option<&Source>) -> String {
    match at {
        Some(at) => format!("Invalid value for {key} at {at}."),
        None => format!("Invalid value for {key}."),
    }
}

/// The setting that `error` is about and where it is set, without a `-c`
/// argument's text. `None` if the error does not say so.
fn at_fault(error: &anyhow::Error) -> Option<(KeyPath, Option<Source>)> {
    let (key, at) = if let Some(place) = error.downcast_ref::<RulePlace>() {
        (place.key.clone(), Some(place.at.clone()))
    } else if let Some(error) = error.downcast_ref::<RolesConfigError>() {
        (error.key()?, error.location().cloned())
    } else if let Some(SkillGrantsError::Rules { at, .. }) = error.downcast_ref() {
        (PERMISSIONS.key(["skill_grants"]), at.clone())
    } else if let ConfigError::Invalid { key, at, .. } = loader_error(error)? {
        (key.clone(), at.clone())
    } else {
        return None;
    };
    Some((key, at.map(Source::without_override_value)))
}

/// The loader's error in `error`. The error of a library that shows it as its
/// own does not have it as a source, so each of these types is named here.
fn loader_error(error: &anyhow::Error) -> Option<&ConfigError> {
    if let Some(SkillGrantsError::Config(error)) = error.downcast_ref() {
        return Some(error);
    }
    if let Some(RegistryError::Config(error)) = error.downcast_ref() {
        return Some(error);
    }
    if let Some(ConsultationError::Settings(error)) = error.downcast_ref() {
        return Some(error);
    }
    error.downcast_ref()
}
