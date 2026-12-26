//! Read-only Verona inspector trial (#144).

mod app;
mod browse;
mod data;
mod semantic;
mod terminal;
mod theme;
mod ui;

use std::{env, error::Error, ffi::OsString, path::PathBuf, process::ExitCode};
use thiserror::Error;

#[derive(Debug, Error)]
enum Failure {
    #[error("usage: inspector --data PATH --themes PATH --theme dark|light")]
    Usage,
    #[error(transparent)]
    Input(#[from] data::LoadError),
    #[error("terminal session failed")]
    Terminal(#[from] std::io::Error),
}

struct Arguments {
    data: PathBuf,
    themes: PathBuf,
    light: bool,
}

impl Arguments {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, Failure> {
        let (mut data, mut themes, mut light) = (None, None, None);
        while let Some(option) = args.next() {
            let value = args.next().ok_or(Failure::Usage)?;
            match option.to_str() {
                Some("--data") if data.is_none() => data = Some(value.into()),
                Some("--themes") if themes.is_none() => themes = Some(value.into()),
                Some("--theme") if light.is_none() => {
                    light = Some(match value.to_str() {
                        Some("dark") => false,
                        Some("light") => true,
                        _ => return Err(Failure::Usage),
                    })
                }
                _ => return Err(Failure::Usage),
            }
        }
        Ok(Self {
            data: data.ok_or(Failure::Usage)?,
            themes: themes.ok_or(Failure::Usage)?,
            light: light.ok_or(Failure::Usage)?,
        })
    }
}

fn run() -> Result<(), Failure> {
    let args = Arguments::parse(env::args_os().skip(1))?;
    let data = data::Bundle::read(&args.data)?;
    let palettes = data::load(&args.themes, "themes")?;
    let mut app = app::App::new(data, palettes, args.light);
    terminal::run(&mut app)?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprint!("inspector: {e}");
            let mut cause = e.source();
            while let Some(c) = cause {
                eprint!(": {}", data::escape(&c.to_string()));
                cause = c.source();
            }
            eprintln!();
            if matches!(e, Failure::Usage) {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
#[path = "../checks/mod.rs"]
mod checks;
