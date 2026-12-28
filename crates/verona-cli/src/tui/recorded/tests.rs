//! Synthetic recorded settings and delayed Journal replies (#1639).

use std::sync::Arc;

use serde_json::json;
use verona_core::session::{EventDraft, Session, SessionEnv};
use verona_model::{
    apply::Payload,
    control::{ApprovalMode, ConfigApplied, ConfigLayer, ControlChange, DecisionKind},
    refs::{ActorRef, SourceRef},
};
use verona_protocol::command::{Control as Change, Effort};
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};

use super::*;
use crate::{
    runtime::blocking,
    tui::{Event, tests::Client},
};

fn append(writer: &mut Session, payload: Payload) -> EventRef {
    let draft = EventDraft::new(writer.next_id(), ActorRef::Harness, payload);
    writer.commit(vec![draft]).unwrap()[0]
}

fn layer(writer: &mut Session, value: &serde_json::Value, source: Option<SourceRef>) {
    let values_ref = writer.put_json(value).unwrap();
    append(
        writer,
        Payload::ConfigApplied(ConfigApplied {
            layer: ConfigLayer::Project,
            values_ref,
            source,
        }),
    );
}

fn recording() -> (SessionEnv, Session) {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    let writer = Session::create(env.clone()).unwrap();
    (env, writer)
}

fn settings() -> SessionReader {
    let (env, mut writer) = recording();
    layer(
        &mut writer,
        &json!({"permissions":{"default_mode":"accept-edits"}, "other":"PRIVATE_VALUE"}),
        Some(SourceRef::External {
            locator: "PRIVATE_LOCATOR".into(),
            digest: None,
        }),
    );
    let role = || "audit\tteam".into();
    writer.set_control(Change::Role { role: role() }).unwrap();
    writer
        .set_control(Change::ModelOverride {
            role: role(),
            provider: "local".into(),
            model: "demo".into(),
            effort: Some(Effort::High),
        })
        .unwrap();
    writer
        .set_control(Change::ClearModelOverride { role: role() })
        .unwrap();
    layer(
        &mut writer,
        &json!({}),
        Some(serde_json::from_value(json!({"type":"future","extra":"PRIVATE_UNKNOWN"})).unwrap()),
    );
    append(
        &mut writer,
        Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::LifecycleProposal,
            mode: ApprovalMode::AcceptAll,
        }),
    );
    layer(
        &mut writer,
        &json!({"verona_settings":"PRIVATE_DECODER"}),
        None,
    );
    SessionReader::open(&env, writer.id()).unwrap()
}

#[test]
fn changes_follow_only_the_four_recorded_inputs_in_event_order() {
    let reader = settings();
    let at = |n| Projection::read(&reader, Seq::new(n)).unwrap();
    let first = at(1);
    assert_eq!(first.changes[0].label, "No previous event");
    assert!(
        first.values[0]
            .detail
            .join(" ")
            .contains("No layers recorded yet")
    );
    assert_eq!(at(3).changes[0].detail[0], r"Role  main → audit\tteam");
    let selected = at(4);
    assert_eq!(
        selected.values[0].detail[2],
        "Model override  local/demo (high)"
    );
    assert_eq!(selected.values[2].detail, ["local/demo (high)"]);
    assert_eq!(
        selected.changes[1].detail,
        [r"audit\tteam  none → local/demo (high)"]
    );
    let cleared = at(5);
    assert_eq!(
        cleared.changes[1].detail,
        [r"audit\tteam  local/demo (high) → none"]
    );
    assert!(
        cleared.values[0]
            .detail
            .join(" ")
            .contains("overrides  none")
    );
    // The same layer kind can be applied repeatedly, even with no value change.
    assert_eq!(at(6).changes[1].label, "Added #6 · project");
    let approval = at(7);
    assert!(
        approval.values[1]
            .detail
            .join(" ")
            .contains("Lifecycle  accept_all")
    );
    assert_eq!(approval.changes.len(), 1);
    assert!(
        approval.changes[0]
            .detail
            .iter()
            .all(|line| line.ends_with("unchanged"))
    );
    let lines = approval
        .values
        .iter()
        .flat_map(|row| &row.detail)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(lines.contains("external") && lines.contains("unknown") && !lines.contains("PRIVATE"));
}

fn journal(reader: SessionReader, head: Seq, width: u16, height: u16) -> Client {
    let mut client = Client::new(width, height);
    client.app.attach_history("test".into(), reader, head);
    client.draw();
    client.key(KeyCode::Char('j'));
    client
}

fn checkbox(client: &Client, checked: bool) -> Rect {
    let toggle = client.tree().node(&Id::Recorded(Control::Toggle)).unwrap();
    assert_eq!(toggle.name, "Changes since previous event");
    assert_eq!(toggle.role, Role::Checkbox);
    assert_eq!(toggle.checked, Some(checked));
    assert_eq!(toggle.actions, [Action::Toggle]);
    assert_eq!(toggle.parent, Some(Id::Dialog));
    let line = client.line(toggle.bounds.y);
    let (before, _) = line.split_once(&toggle.name).unwrap();
    assert!(before.contains(if checked { "[x]" } else { "[ ]" }));
    let selected = client.line(2).find("[Journal]").unwrap();
    client.assert_contrast(u16::try_from(selected + 1).unwrap(), 2);
    client.assert_contrast(
        u16::try_from(before.chars().count()).unwrap(),
        toggle.bounds.y,
    );
    assert!(client.line(3).contains("Recorded settings"));
    assert_eq!(
        client.tree().node(&Id::List).unwrap().parent,
        Some(Id::Dialog)
    );
    toggle.bounds
}

fn text(client: &Client) -> String {
    (0..client.buffer().area.height)
        .map(|y| client.line(y))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_layer_visit_from_resolved_restores_both_the_dialog_and_the_calling_tab() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    let mut client = journal(reader, Seq::new(8), 60, 18);
    client.settle().await;
    client.key(KeyCode::Home);
    client.key(KeyCode::Down);
    client.key(KeyCode::Char('a'));
    client.key(KeyCode::Char('e'));
    client.settle().await;
    assert!(client.line(2).contains("[Resolved]"));
    let before = client.buffer().clone();
    client.key(KeyCode::Char('b'));
    client.settle().await;
    assert!(client.line(3).contains("N 2   H 8"));
    client.key(KeyCode::End);
    let layer = client.buffer().clone();
    client.key(KeyCode::Char('o'));
    client.settle().await;
    assert!(client.line(2).contains("[Journal]"));
    assert!(client.line(4).contains("Highlight 2"));
    client.key(KeyCode::Esc);
    assert_eq!(client.buffer(), &layer);
    client.key(KeyCode::Esc);
    assert_eq!(client.buffer(), &before);
}

#[tokio::test]
async fn the_toggle_belongs_to_the_committed_dialog_and_uses_n_not_highlight() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    for (width, height, light) in [(60, 18, false), (96, 28, true), (140, 42, false)] {
        let mut client = journal(reader.clone(), Seq::new(8), width, height);
        client.settle().await;
        if light {
            client.key(KeyCode::Char('t'));
        }
        client.key(KeyCode::Home);
        client.key(KeyCode::Down);
        client.key(KeyCode::Char('a'));
        client.key(KeyCode::End);
        assert!(client.line(4).contains("Highlight 8"));
        let old = client.tree().request(Id::List, Action::End);
        let before = client.buffer().clone();
        client.key(KeyCode::Char('b'));
        client.settle().await;
        assert!(client.line(3).contains("N 2   H 8"));
        assert!(text(&client).contains("Permission  accept-edits"));
        let area = checkbox(&client, false);
        let values = client.buffer().clone();
        assert!(client.tree().node(&Id::Quit).is_none());
        assert!(client.tree().node(&Id::Back).is_none());
        assert_eq!(client.app.act(&old), None);
        assert_eq!(client.focus(), &Id::Row(Item::Recorded(Entry::Summary)));
        client.key(KeyCode::Char('a'));
        client.key(KeyCode::Char('q'));
        assert_eq!(client.buffer(), &values);
        client.click(area.x + 1, area.y);
        checkbox(&client, true);
        assert!(text(&client).contains("#1 → #2"));
        assert!(text(&client).contains("Added #2"));
        if width > 60 {
            assert!(text(&client).contains("Permission  default → accept-edits"));
        }
        let stale = client
            .tree()
            .request(Id::Recorded(Control::Toggle), Action::Toggle);
        client.action(Id::Recorded(Control::Toggle), Action::Toggle);
        checkbox(&client, false);
        assert_eq!(client.buffer(), &values);
        client.key(KeyCode::Char('x'));
        checkbox(&client, true);
        client.key(KeyCode::Esc);
        assert_eq!(client.app.act(&stale), None);
        client.draw();
        assert_eq!(client.buffer(), &before);
    }
}

#[tokio::test]
async fn pinned_and_following_settings_keep_their_filter_during_appends() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    for following in [false, true] {
        let mut client = journal(reader.clone(), Seq::new(2), 96, 28);
        client.settle().await;
        if following {
            client.key(KeyCode::Char('f'));
            client.settle().await;
        }
        client.key(KeyCode::Char('b'));
        let late = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
        client.key(KeyCode::Char('/'));
        client.event(&Event::Paste("Settings".into()));
        for at in [3, 4] {
            client.app.observe_head(reader.id(), Seq::new(at));
            client.draw();
            assert_eq!(client.focus(), &Id::Filter);
        }
        client.app.complete(late);
        client.draw();
        if following {
            assert!(!text(&client).contains("Settings at #2"));
        }
        client.settle().await;
        assert_eq!(client.focus(), &Id::Filter);
        client.key(KeyCode::Esc);
        checkbox(&client, false);
        let expected = if following { 4 } else { 2 };
        assert!(text(&client).contains(&format!("N {expected}   H 4")));
        assert!(text(&client).contains(&format!("Settings at #{expected}")));
        assert_eq!(text(&client).contains("local/demo"), following);
    }
}

#[tokio::test]
async fn cancelling_a_filter_after_appends_finds_the_layer_by_id_and_restores_detail_focus() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    let mut client = journal(reader.clone(), Seq::new(2), 60, 18);
    client.settle().await;
    client.key(KeyCode::Char('f'));
    client.key(KeyCode::Char('b'));
    client.settle().await;
    client.key(KeyCode::End);
    let layer = client.focus().clone();
    client.key(KeyCode::Tab);
    client.key(KeyCode::End);
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("no matches".into()));
    // The model override at #4 inserts a row before the selected layer.
    for at in [3, 4] {
        client.app.observe_head(reader.id(), Seq::new(at));
        client.draw();
        assert_eq!(client.focus(), &Id::Filter);
        assert!(client.tree().node(&layer).is_none());
    }
    client.settle().await;
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &Id::Detail);
    assert_eq!(client.tree().node(&layer).unwrap().selected, Some(true));
    assert!(text(&client).contains("N 4   H 4"));
    assert!(text(&client).contains("Open event #2"));
}

#[tokio::test]
async fn following_a_layer_keeps_both_return_paths_and_reloads_the_new_pin() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    for (resolved, delayed) in [(false, false), (false, true), (true, false)] {
        let mut client = journal(reader.clone(), Seq::new(6), 60, 18);
        client.settle().await;
        client.key(KeyCode::Char('f'));
        if resolved {
            client.key(KeyCode::Char('e'));
            client.settle().await;
        } else {
            client.key(KeyCode::Up);
            client.key(KeyCode::Tab);
        }
        client.key(KeyCode::Char('b'));
        client.settle().await;
        client.key(KeyCode::End);
        let layer = client.focus().clone();
        client.key(KeyCode::Char('o'));
        client.app.observe_head(reader.id(), Seq::new(7));
        client.draw();
        if !delayed {
            client.settle().await;
            assert_eq!(client.focus(), &Id::Row(Item::Event(Seq::new(6))));
        }
        client.key(KeyCode::Esc);
        if delayed {
            assert!(text(&client).contains("Reading settings"));
            assert!(client.tree().node(&layer).is_none());
            client.settle().await;
        }
        assert_eq!(client.focus(), &layer);
        assert!(text(&client).contains("N 7   H 7"));
        client.key(KeyCode::Char('x'));
        assert!(text(&client).contains("#6 → #7"));
        assert!(!text(&client).contains("Added #6"));
        client.key(KeyCode::Esc);
        if resolved {
            assert!(client.line(2).contains("[Resolved]"));
            assert!(client.line(3).contains("N 7   H 7"));
            assert!(client.line(3).contains("Loading context"));
            client.settle().await;
            assert!(!client.line(3).contains("Loading context"));
        } else {
            assert_eq!(client.focus(), &Id::Detail);
            assert!(client.line(4).contains("Highlight 5"));
        }
    }
}

#[tokio::test]
async fn reopening_the_same_session_drops_the_layer_visit_before_another_append() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    let mut client = journal(reader.clone(), Seq::new(2), 60, 18);
    client.settle().await;
    client.key(KeyCode::Char('b'));
    client.settle().await;
    client.key(KeyCode::End);
    client.key(KeyCode::Char('o'));
    // The first draw of the new session may already include a newer head.
    client
        .app
        .attach_history("test".into(), reader.clone(), Seq::new(2));
    client.app.history.toggle_follow();
    client.app.observe_head(reader.id(), Seq::new(4));
    client.draw();
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Event(Seq::new(4))));
    client.key(KeyCode::Esc);
    assert!(client.line(2).contains("[Sessions]"));
    assert!(client.tree().node(&Id::Dialog).is_none());
}

#[tokio::test]
async fn an_unreadable_snapshot_can_be_left_and_a_delayed_read_cannot_replace_the_next_pin() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    let mut client = journal(reader, Seq::new(8), 60, 18);
    client.settle().await;
    client.key(KeyCode::Char('b'));
    client.settle().await;
    assert!(text(&client).contains("Settings unavailable"));
    assert!(!text(&client).contains("PRIVATE"));
    client.key(KeyCode::Char('x'));
    assert!(text(&client).contains("Settings unavailable"));
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('['));
    client.key(KeyCode::Char('b'));
    let late = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    client.key(KeyCode::Esc);
    client.key(KeyCode::Home);
    client.key(KeyCode::Char('a'));
    client.key(KeyCode::Char('b'));
    client.key(KeyCode::Char('x'));
    client.app.complete(late);
    client.draw();
    assert!(text(&client).contains("Reading settings"));
    client.settle().await;
    assert!(text(&client).contains("No previous event"));
    client.key(KeyCode::Char('x'));
    assert!(text(&client).contains("Settings at #1"));
}

fn filter(client: &mut Client, needle: &str) {
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste(needle.into()));
    client.key(KeyCode::Enter);
}

async fn role_changes() -> (SessionReader, Seq) {
    blocking(|| {
        let (env, mut writer) = recording();
        for number in 0..25 {
            writer.set_control(Change::Role {
                role: format!("role-{number}").into(),
            })?;
        }
        Ok((SessionReader::open(&env, writer.id())?, writer.head()))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn an_append_behind_settings_keeps_the_highlight_on_its_screen_row() {
    let (reader, head) = role_changes().await;
    let before = Seq::new(head.get() - 1);
    for following in [false, true] {
        let mut client = journal(reader.clone(), before, 60, 18);
        client.settle().await;
        client.key(KeyCode::Char(if following { 'f' } else { 'a' }));
        for _ in 0..5 {
            client.key(KeyCode::Up);
        }
        let row = client.focus().clone();
        let bounds = client.tree().node(&row).unwrap().bounds;
        client.key(KeyCode::Char('b'));
        client.app.observe_head(reader.id(), head);
        client.settle().await;
        client.key(KeyCode::Esc);
        assert_eq!(client.focus(), &row);
        assert_eq!(client.tree().node(&row).unwrap().bounds, bounds);
        let position = client.app.history.position().unwrap();
        assert_eq!(position.applied, if following { head } else { before });
        assert_eq!(position.head, head);
    }
}

#[tokio::test]
async fn a_layer_visit_resumes_a_delayed_journal_refresh_unless_superseded() {
    let reader = blocking(|| Ok(settings())).await.unwrap();
    for (advanced, repin) in [(false, false), (true, false), (false, true)] {
        let mut client = journal(reader.clone(), Seq::new(6), 60, 18);
        client.settle().await;
        client.key(KeyCode::Up);
        client.key(KeyCode::Char('r'));
        let late = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
        assert!(client.line(4).contains("Checking for new events"));
        // Neither a transient notice nor a focus change cancels the check.
        if advanced {
            client.key(KeyCode::Char(':'));
            client.key(KeyCode::Char('0'));
            client.key(KeyCode::Enter);
            assert!(client.line(4).contains("from 1 through H"));
        }
        client.key(KeyCode::Tab);
        assert_eq!(client.focus(), &Id::Detail);
        assert!(client.line(4).contains("Checking for new events"));
        client.key(KeyCode::Char('b'));
        client.settle().await;
        client.key(KeyCode::End);
        client.key(KeyCode::Char('o'));
        if advanced {
            client.app.observe_head(reader.id(), Seq::new(7));
        }
        // The cancelled read saw H=8. It cannot advance the temporary
        // Journal or replace the highlight of the selected layer.
        client.app.complete(late);
        client.draw();
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Event(Seq::new(6))));
        let head = if advanced { 7 } else { 6 };
        assert_eq!(client.app.history.position().unwrap().head, Seq::new(head));

        client.key(KeyCode::Esc);
        client.key(KeyCode::Esc);
        if repin {
            // A deliberate pin change supersedes even a restarted check.
            client.key(KeyCode::Tab);
            client.key(KeyCode::Up);
            client.key(KeyCode::Char('a'));
        }
        client.settle().await;
        if repin {
            assert_eq!(client.focus(), &Id::Row(Item::Event(Seq::new(4))));
            assert!(client.line(3).contains("N 4   H 6"));
        } else {
            // An append observed during the visit already answered the
            // refresh. Otherwise the new head read should discover event 8.
            let head = if advanced { 7 } else { 8 };
            assert_eq!(client.focus(), &Id::Detail);
            assert!(client.line(3).contains(&format!("N 6   H {head}")));
            assert!(
                client
                    .line(4)
                    .contains(&format!("Highlight 5   Page 1–{head}"))
            );
        }
        assert!(!text(&client).contains("Checking for new events"));
    }
}

#[tokio::test]
async fn origin_and_both_return_anchors_survive_late_page_replies() {
    let (reader, head) = role_changes().await;
    for delayed in [true, false] {
        let mut client = journal(reader.clone(), head, 60, 18);
        let late = if delayed {
            Some(client.app.jobs.join_next().await.unwrap().unwrap().unwrap())
        } else {
            client.settle().await;
            filter(&mut client, "config");
            client.key(KeyCode::Up);
            client.key(KeyCode::Tab);
            None
        };
        let original = client.buffer().clone();
        client.action(Id::Recorded(Control::Open), Action::Activate);
        client.settle().await;
        filter(&mut client, "user_action");
        client.key(KeyCode::End);
        client.key(KeyCode::Up);
        client.key(KeyCode::Tab);
        client.key(KeyCode::End);
        let settings = client.buffer().clone();
        client.key(KeyCode::Char('x'));
        client.key(KeyCode::Char('x'));
        assert_eq!(client.buffer(), &settings);
        client.key(if delayed {
            KeyCode::Enter
        } else {
            KeyCode::Char('o')
        });
        if let Some(reply) = late {
            client.app.complete(reply);
            client.draw();
        }
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Event(Seq::new(25))));
        assert_eq!(client.app.history.position().unwrap().applied, head);
        client.key(KeyCode::Esc);
        assert_eq!(client.buffer(), &settings);
        assert_eq!(client.focus(), &Id::Detail);
        client.key(KeyCode::Esc);
        client.settle().await;
        if delayed {
            assert_eq!(client.focus(), &Id::Row(Item::Event(head)));
        } else {
            assert_eq!(client.buffer(), &original);
        }
    }
}

#[test]
fn origin_lookup_stops_at_the_pin_and_skips_foreign_sessions() {
    let (env, mut writer) = recording();
    let values_ref = writer.put_json(&json!({})).unwrap();
    let events = writer
        .commit(
            (0..258)
                .map(|_| {
                    EventDraft::new(
                        writer.next_id(),
                        ActorRef::Harness,
                        Payload::ConfigApplied(ConfigApplied {
                            layer: ConfigLayer::Project,
                            values_ref,
                            source: None,
                        }),
                    )
                })
                .collect(),
        )
        .unwrap();
    let first = events[0];
    let foreign = EventRef {
        session_id: writer.next_id(),
        ..first
    };
    let reader = SessionReader::open(&env, writer.id()).unwrap();
    let found = origins(
        &reader,
        Seq::new(258),
        [first, foreign, events[256], events[257]],
    )
    .unwrap();
    assert_eq!(
        found,
        BTreeMap::from([(first, Seq::new(2)), (events[256], Seq::new(258))])
    );
}
