//! A failed check for each setting that no session can start with (#1465).

use super::Report;
use crate::settings::offline::{Failure, SETTINGS, Setting, Views, at_fault};
use verona_config::layer::{KeyPath, Source};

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
