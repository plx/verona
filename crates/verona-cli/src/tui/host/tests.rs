//! The opening boundary and a cancellation that races a real writer (#1646).

use clap::Parser;
use verona_testkit::scripted::Script;

use super::*;
use crate::{
    args::{Cli, Command},
    run::foreground::tests::Recording,
    tui::{Event, sessions, tests::Client},
};

fn client() -> Client {
    let mut client = Client::new(60, 18);
    let options = Cli::try_parse_from(["verona", "tui"]).unwrap();
    let Command::Tui(args) = options.command else {
        panic!("expected the terminal client");
    };
    client.app.host.configure(&args, &options.logging);
    client.app.project =
        Some(AbsolutePath::try_from(std::path::PathBuf::from("/example")).unwrap());
    client.draw();
    client
}

#[test]
fn the_click_is_only_a_confirmation_and_a_stale_confirm_cannot_start() {
    let mut client = client();
    let start = client
        .tree()
        .node(&Id::Host(Control::Start))
        .unwrap()
        .bounds;
    client.click(start.x, start.y);
    assert_eq!(client.focus(), &Id::Host(Control::Confirm));
    let confirm = client
        .tree()
        .request(Id::Host(Control::Confirm), Action::Activate);
    assert!(client.tree().node(&Id::List).is_none());
    client.event(&Event::Paste("\r\nl\u{13}".into()));
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('n'));
    assert_eq!(client.app.act(&confirm), None);
    assert!(client.app.host.pending.is_none());
    client.action(Id::Host(Control::Confirm), Action::Activate);
    assert!(client.app.host.pending.is_some());
    assert_eq!(client.focus(), &Id::Host(Control::Dismiss));
    assert!(client.tree().node(&Id::Host(Control::Confirm)).is_none());
    client.key(KeyCode::Esc);
    assert!(client.line(0).contains("Cancelling"));
}

#[test]
fn the_blank_line_below_the_buttons_cannot_confirm_cancel_or_quit() {
    let mut client = client();
    client.key(KeyCode::Char('n'));
    let confirm = Id::Host(Control::Confirm);
    for (width, height) in [(96, 28), (60, 18)] {
        client.resize(width, height);
        assert_eq!(client.line(height - 1).trim(), "");
        for id in [confirm.clone(), Id::Host(Control::Dismiss), Id::Quit] {
            let bounds = client.tree().node(&id).unwrap().bounds;
            client.click(bounds.x + 2, height - 1);
            assert!(client.app.host.pending.is_none());
            assert_eq!(client.focus(), &confirm);
            assert_eq!(bounds.bottom(), height - 1);
        }
    }
    let bounds = client.tree().node(&confirm).unwrap().bounds;
    assert!(client.line(bounds.y).contains("Enter Start"));
    client.click(bounds.x + 2, bounds.y);
    assert!(client.app.host.pending.is_some());
}

async fn opened() -> (Recording, Opened) {
    let (fixture, writer) = Recording::open(Script::new()).await;
    let project = fixture.project_id();
    let info = writer
        .reader()
        .offload(move |r| LiveSettings::read(r, project, false, ModelId::new("selected"), false))
        .await
        .unwrap();
    (fixture, Opened { writer, info })
}

#[tokio::test]
async fn a_cancelled_open_reconciles_the_writer_before_another_start() {
    let (fixture, opened) = opened().await;
    let id = opened.info.session;
    let store = fixture.store();
    assert!(store.try_session_writer(id).is_err());
    let mut client = client();
    client.key(KeyCode::Char('n'));
    client.key(KeyCode::Enter);
    // Setup has acquired the writer, but its reply has not been delivered.
    let pending = client.app.host.pending.as_mut().unwrap();
    pending.work = async move { (Ok(Outcome::Open(Box::new(opened))), Interrupt::never()) }.boxed();
    client.key(KeyCode::Esc);
    client.key(KeyCode::Enter);
    assert!(client.tree().node(&Id::Host(Control::Start)).is_none());
    let host = &mut client.app.host;
    let reply = host.wait().await;
    let result = host.finish(reply, &mut Interrupt::never()).await.unwrap();
    assert!(result.is_none());
    client.draw();
    assert!(client.line(0).contains("Writer closed"));
    assert!(client.line(2).contains(&id.to_string()));
    assert_eq!(fixture.requests(), 0);
    drop(store.try_session_writer(id).unwrap());
    client.key(KeyCode::Esc);
    assert!(client.tree().node(&Id::Host(Control::Start)).is_some());
}

#[tokio::test]
async fn browsing_another_recording_marks_the_live_writer_as_elsewhere() {
    let (active, live) = opened().await;
    let active_id = live.info.session;
    let active_reader = live.writer.reader();
    let latest = live.head();
    assert!(latest > Seq::new(1));
    let (other, recording) = opened().await;
    let inspected_id = recording.info.session;
    assert_ne!(active_id, inspected_id);
    let reader = recording.writer.reader();
    let head = recording.head();
    recording.writer.close().await.unwrap();

    let mut client = client();
    client.app.start_writer(live);
    client.settle().await;
    client.key(KeyCode::Esc);
    assert!(!client.line(0).contains("elsewhere"));
    for (panel, tab, follow) in [('e', "[Resolved]", true), ('j', "[Journal]", false)] {
        client.key(KeyCode::Char('s'));
        client.app.sessions.show_writer(
            sessions::Opened {
                project: other.project_id(),
                reader: reader.clone(),
                head,
            },
            &mut client.app.jobs,
        );
        client.settle().await;
        assert!(!client.app.history.following());
        client.key(KeyCode::Char(panel));
        client.settle().await;
        assert!(client.line(2).contains(tab));
        assert!(client.line(0).contains("Live elsewhere"));
        client.key(KeyCode::Char('l'));
        assert!(client.line(0).contains(&active_id.to_string()));
        client.key(KeyCode::Tab);
        assert!(client.line(0).contains("Live elsewhere"));
        assert_eq!(client.app.history.position().unwrap().session, inspected_id);

        // A slow summary can predate the writer's most recent head.
        client.key(KeyCode::Char('s'));
        client.app.sessions.show_writer(
            sessions::Opened {
                project: active.project_id(),
                reader: active_reader.clone(),
                head: Seq::new(1),
            },
            &mut client.app.jobs,
        );
        client.settle().await;
        assert!(!client.line(0).contains("elsewhere"));
        assert_eq!(client.app.history.following(), follow);
        let position = client.app.history.position().unwrap();
        assert_eq!(position.session, active_id);
        assert_eq!(position.head, latest);
        assert_eq!(position.applied, if follow { latest } else { Seq::new(1) });
        if follow {
            client.key(KeyCode::Char('j'));
            client.settle().await;
            client.key(KeyCode::Home);
            client.key(KeyCode::Char('a'));
            client.settle().await;
        }
    }
    client.app.shutdown(Ok(crate::Exit::Success)).await.unwrap();
    assert_eq!((active.requests(), other.requests()), (0, 0));
}

#[tokio::test]
async fn long_model_names_and_the_budget_below_them_remain_readable() {
    let (fixture, mut opened) = opened().await;
    let mut client = client();
    opened.info.requested = ModelId::new(format!(
        "company/{}model-ZZ",
        "western-regional-".repeat(40)
    ));
    opened.info.limits.session.iterations = Some(17);
    client.key(KeyCode::Char('n'));
    client.key(KeyCode::End);
    client.app.start_writer(opened);
    client.settle().await;
    let visible =
        |c: &Client, text: &str| (0..c.buffer().area.height).any(|row| c.line(row).contains(text));
    assert!(client.line(0).contains("PgUp"));
    assert!(visible(&client, "Requested model"));
    assert!(!visible(&client, "17 model invocations"));
    client.key(KeyCode::PageDown);
    assert!(visible(&client, "model-ZZ"));
    assert!(visible(&client, "17 model invocations"));
    assert_eq!(client.focus(), &Id::Host(Control::Compose));
    client.resize(140, 42);
    assert!(visible(&client, "Requested model"));
    assert!(visible(&client, "17 model invocations"));
    assert!(!client.line(0).contains("PgUp"));
    client.resize(60, 18);
    assert!(visible(&client, "17 model invocations"));
    client.action(Id::Host(Control::Details), Action::Home);
    assert!(visible(&client, "Requested model"));
    client.key(KeyCode::End);
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('u'));
    assert!(visible(&client, "Requested model"));
    assert_eq!(fixture.requests(), 0);
    client.app.shutdown(Ok(crate::Exit::Success)).await.unwrap();
}

#[tokio::test]
async fn the_ready_screen_fits_at_minimum_size_and_never_sends() {
    let (fixture, mut opened) = opened().await;
    let mut client = client();
    opened.info.limits.session.iterations = Some(3);
    opened.info.limits.session.tokens = Some(verona_types::BilledTokens::new(1000));
    client.app.start_writer(opened);
    client.settle().await;
    assert!(client.line(4).contains("untrusted"));
    assert!(client.line(6).contains("Requested model selected"));
    assert!(client.line(10).contains("3 model invocations"));
    assert!(client.line(11).contains("1000 provider tokens"));
    assert_eq!(client.focus(), &Id::Host(Control::Compose));
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('s'));
    let opened = client.app.sessions.opened().unwrap();
    assert_eq!(
        opened.reader.id(),
        client.app.history.position().unwrap().session
    );
    assert_eq!(opened.project, fixture.project_id());
    assert!(client.tree().node(&Id::Host(Control::Start)).is_none());
    client.key(KeyCode::Char('u'));
    client.key(KeyCode::Enter);
    assert!(client.line(0).contains("Active "));
    assert!(client.line(0).contains("Ctrl-Q Quit"));
    let quit = client.tree().node(&Id::Quit).unwrap().bounds;
    let click = super::super::tests::click(quit.x, quit.y);
    assert_eq!(client.app.input(&click), Some(crate::Exit::Success));
    assert_eq!(fixture.requests(), 0);
    client.app.shutdown(Ok(crate::Exit::Success)).await.unwrap();
}

#[tokio::test]
async fn resume_keeps_an_explicit_pin_at_the_last_seen_head() {
    for (actions, pinned) in [("", false), ("a", true), ("f", false), ("ff", true)] {
        let (fixture, opened) = opened().await;
        let mut client = client();
        // Another writer appended after the Inspector sampled the store.
        // At the time of the pin, N and H were equal.
        let seen = Seq::new(1);
        let head = opened.head();
        assert!(head > seen);
        client
            .app
            .attach_history(fixture.project_id(), opened.writer.reader(), seen);
        client.draw();
        client.key(KeyCode::Char('j'));
        client.settle().await;
        for ch in actions.chars() {
            client.key(KeyCode::Char(ch));
            client.settle().await;
        }
        client.app.start_writer(opened);
        client.settle().await;
        let position = client.app.history.position().unwrap();
        assert_eq!(position.head, head);
        assert_eq!(position.applied, if pinned { seen } else { head });
        assert_eq!(client.app.history.following(), !pinned);
        assert_eq!(fixture.requests(), 0);
        client.app.shutdown(Ok(crate::Exit::Success)).await.unwrap();
    }
}

#[tokio::test]
async fn resume_confirms_the_displayed_identity_without_rewinding_the_writer() {
    let (fixture, mut opened) = opened().await;
    let mut client = client();
    let session = opened.info.session;
    opened.info.project = ProjectId::new("PRIVATE_ORIGIN_CANARY-0123456789abcdef");
    let head = opened.head();
    let pin = Seq::new(1);
    assert!(head > pin);
    client.app.sessions.show_writer(
        sessions::Opened {
            project: opened.info.project.clone(),
            reader: opened.writer.reader(),
            head,
        },
        &mut client.app.jobs,
    );
    client.settle().await;
    assert!(client.app.history.apply(pin));
    client.draw();
    // Even an existing selection on another tab is hidden in Guide.
    let resume = Id::Host(Control::Resume);
    assert!(client.tree().node(&resume).is_none());
    client.key(KeyCode::Char('s'));
    let button = client.tree().node(&resume).unwrap().bounds;
    client.click(button.x, button.y);
    assert_eq!(client.focus(), &Id::Host(Control::Confirm));
    assert!(client.line(2).contains("Project …0123456789abcdef"));
    assert!(!client.line(2).contains("PRIVATE_ORIGIN_CANARY"));
    assert!(client.line(3).contains(&session.to_string()));
    assert!(client.line(4).contains("Inspecting event 1"));
    assert!(client.line(5).contains("older pin"));
    assert!(client.app.host.pending.is_none());
    let stale = client
        .tree()
        .request(Id::Host(Control::Confirm), Action::Activate);
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('n'));
    assert!(client.line(0).contains("new session"));
    assert_eq!(client.app.act(&stale), None);
    assert!(client.app.host.pending.is_none());
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('R'));
    opened.info.recovery = Some(Recovery {
        cancelled: 1,
        effects: 2,
        dispatches: 3,
    });
    client.app.start_writer(opened);
    client.settle().await;
    assert!(client.line(2).contains("Project …0123456789abcdef"));
    assert!(!client.line(2).contains("PRIVATE_ORIGIN_CANARY"));
    assert!(
        client
            .line(8)
            .contains("Cancelled calls 1 · Unknown effects 2")
    );
    assert!(client.line(9).contains("Unknown provider outcomes 3"));
    assert!(client.tree().node(&resume).is_none());
    let position = client.app.history.position().unwrap();
    assert_eq!((position.applied, position.head), (pin, head));
    assert_eq!(fixture.requests(), 0);
    client.app.shutdown(Ok(crate::Exit::Success)).await.unwrap();
}
