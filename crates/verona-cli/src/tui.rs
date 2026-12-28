//! Offline terminal inspector (#1633).
//!
//! Register panels here. Keep input and drawing on the same App, with
//! commands and their results outside the draw path. Use a Completion
//! variant for each background read and add its tests beside the panel.
//! The real-terminal harness lives in tests/run/tui.

mod terminal;

use anyhow::{Context, Result};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use futures::StreamExt;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Stylize},
    text::Line,
    widgets::{Block, Paragraph},
};
use tokio::task::JoinSet;
use verona_types::{AbsolutePath, escape::Escaped};

use crate::{Exit, args::TuiArgs, runtime::Interrupt, settings};

pub(crate) use terminal::run;

enum Completion {
    Project(AbsolutePath),
}

async fn drive(
    args: &TuiArgs,
    screen: &mut terminal::Screen,
    mut events: EventStream,
    interrupt: &mut Interrupt,
    stop: impl Future<Output = ()> + Send,
) -> Result<Exit> {
    let mut app = App::default();
    let mut jobs = JoinSet::new();
    let directory = args.cwd.clone();
    jobs.spawn_blocking(move || {
        settings::working_directory(directory.as_deref()).map(Completion::Project)
    });
    tokio::pin!(stop);
    loop {
        screen
            .draw(|frame| app.draw(frame))
            .context("drawing the terminal")?;
        tokio::select! {
            () = interrupt.pressed() => return Ok(Exit::Interrupted),
            () = &mut stop => return Ok(Exit::Success),
            Some(job) = jobs.join_next(), if !jobs.is_empty() => {
                app.complete(job.context("joining a terminal worker")??);
            }
            event = events.next() => {
                let event = event.context("terminal input ended")?.context("reading terminal input")?;
                if let Some(exit) = app.input(&event) {
                    return Ok(exit);
                }
            }
        }
    }
}

#[derive(Default)]
struct App {
    project: Option<AbsolutePath>,
    help: bool,
    paste: bool,
    help_button: Rect,
    quit_button: Rect,
}

impl App {
    fn complete(&mut self, completion: Completion) {
        match completion {
            Completion::Project(cwd) => self.project = Some(cwd),
        }
    }

    fn input(&mut self, event: &Event) -> Option<Exit> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Some(Exit::Interrupted);
                }
                KeyCode::Char('q') => return Some(Exit::Success),
                KeyCode::Char('?') | KeyCode::F(1) => self.help = !self.help,
                KeyCode::Esc => self.help = false,
                _ => {}
            },
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                let hit = (mouse.column, mouse.row).into();
                if self.quit_button.contains(hit) {
                    return Some(Exit::Success);
                }
                if self.help_button.contains(hit) {
                    self.help = !self.help;
                }
            }
            Event::Paste(_) => self.paste = true,
            Event::Key(_)
            | Event::Mouse(_)
            | Event::Resize(..)
            | Event::FocusGained
            | Event::FocusLost => {}
        }
        None
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.width < 60 || area.height < 18 {
            self.help_button = Rect::default();
            self.quit_button = Rect::default();
            frame.render_widget("Resize to 60 x 18 or larger.  q Quit", area);
            return;
        }
        let [bar, body, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let [title, help, quit] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(9),
            Constraint::Length(9),
        ])
        .areas(bar);
        self.help_button = help;
        self.quit_button = quit;
        for (label, rect) in [
            ("  VERONA    Inspector    /    Offline", title),
            (" ? Help", help),
            (" q Quit", quit),
        ] {
            frame.render_widget(Line::from(label).bold().black().bg(Color::Cyan), rect);
        }
        let (title, lines) = if self.help {
            (
                " Help ",
                vec![
                    Line::from("  The inspector opens a project without starting a session."),
                    Line::from(""),
                    Line::from("  ? or F1    Toggle help"),
                    Line::from("  Esc        Return to the project"),
                    Line::from("  q          Quit"),
                    Line::from("  Ctrl-C     Interrupt and quit"),
                ],
            )
        } else if let Some(cwd) = &self.project {
            let name = cwd
                .as_path()
                .file_name()
                .unwrap_or(cwd.as_path().as_os_str());
            (
                " Project ",
                vec![
                    Line::from(format!("  {}", Escaped::line(name.to_string_lossy()))).bold(),
                    Line::from(""),
                    Line::from("  No session open."),
                    Line::from("  Use verona sessions -C DIR to list recordings."),
                ],
            )
        } else {
            (" Project ", vec![Line::from("  Opening project…")])
        };
        frame.render_widget(
            Paragraph::new(lines).block(Block::bordered().title(title)),
            body,
        );
        let message = if self.paste {
            "  Paste ignored outside an editor"
        } else {
            "  Read only"
        };
        frame.render_widget(message.cyan(), status);
    }
}
