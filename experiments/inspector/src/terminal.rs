//! Fullscreen Crossterm lifetime and event pump (#144).

use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    },
    execute,
};
use std::io::{self, stdout};

use crate::{
    app::{App, Local},
    ui,
};

fn clear_modes() -> io::Result<()> {
    execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, Show)
}

pub fn run(app: &mut App) -> io::Result<()> {
    let result = (|| {
        let mut terminal = ratatui::try_init()?;
        let restore = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Err(e) = clear_modes() {
                eprintln!("could not restore input modes: {e}");
            }
            restore(info);
        }));
        execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)?;
        loop {
            terminal.draw(|frame| ui::draw(frame, app, &mut crate::semantic::Noop))?;
            if app.handle(event::read()?, &mut Local) {
                return Ok(());
            }
        }
    })();
    // Attempt all three, even when initialization or drawing failed.
    result.and(clear_modes()).and(ratatui::try_restore())
}
