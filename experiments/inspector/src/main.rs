//! Offline Verona Inspector, independent tui-lipan evaluation (#144).

mod browser;
mod client;
mod dialog;
mod document;
mod fixture;
mod theme;
mod view;

use std::{env, error::Error, path::PathBuf, process::ExitCode};

use client::Inspector;
use fixture::{Bundle, Problem, load};
use tui_lipan::{App, ContrastPolicy, FocusPolicy, UserKeymapPolicy};

fn app() -> App {
    App::new()
        .title("Verona Inspector")
        .mouse(true)
        .motion(tui_lipan::MotionPreference::Off)
        .user_keymap_policy(UserKeymapPolicy::Disabled)
        .global_quit(None)
        .focus_policy(FocusPolicy::Manual)
        .contrast_policy(ContrastPolicy::Off)
}

fn run() -> Result<(), Box<dyn Error>> {
    let (mut data, mut themes, mut dark) = (None, None, None);
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next().ok_or(Problem::Arguments)?;
        match arg.to_str() {
            Some("--data") if data.is_none() => data = Some(PathBuf::from(value)),
            Some("--themes") if themes.is_none() => themes = Some(PathBuf::from(value)),
            Some("--theme") if dark.is_none() => {
                dark = Some(match value.to_str() {
                    Some("dark") => true,
                    Some("light") => false,
                    _ => return Err(Problem::Arguments.into()),
                })
            }
            _ => return Err(Problem::Arguments.into()),
        }
    }
    let data = load::<Bundle>("bundle", &data.ok_or(Problem::Arguments)?)?.prepare()?;
    let themes = load("palettes", &themes.ok_or(Problem::Arguments)?)?;
    app()
        .mount(Inspector::new(
            data,
            themes,
            dark.ok_or(Problem::Arguments)?,
        ))
        .run()?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprint!("inspector: {}", fixture::safe(&err.to_string()));
            let mut next = err.source();
            while let Some(cause) = next {
                eprint!(": {}", fixture::safe(&cause.to_string()));
                next = cause.source();
            }
            eprintln!();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;

// The standalone terminal has no native window or AT client. Link the host only for the trial.
#[cfg(test)]
mod access;
