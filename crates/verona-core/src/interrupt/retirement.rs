//! Steering at the boundary between two turns (#690).

use super::*;
use futures::FutureExt;
use proptest::strategy::Strategy;

#[tokio::test]
async fn sending_with_reserved_capacity_after_the_receiver_retires_settles() {
    let input = RunInput::default();
    let steering = input.handle.clone();
    let other = steering.clone();
    let (reply, response) = oneshot::channel();
    // Sender::send can reserve a slot just before the loop replaces its
    // RunInput, then publish the command after the receiver's final drain.
    let permit = steering.0.reserve().await.unwrap();
    drop(input);
    permit.send(Command {
        id: None,
        action: Action::Interrupt(reply),
    });
    assert!(other.0.is_closed());
    assert!(matches!(
        steering.acknowledgement(response).now_or_never(),
        Some(Err(SteeringError::RunEnded))
    ));
    drop(other);
}

fn session() -> Session {
    use std::sync::Arc;
    use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
    Session::create(crate::session::SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap()
}

#[tokio::test]
async fn a_writer_error_survives_retirement_before_the_caller_resumes() {
    let mut session = session();
    let mut input = RunInput::default();
    let handle = input.handle.clone();
    let send = handle.send(
        Item::text(verona_content::item::Role::User, "too early"),
        None,
    );
    tokio::pin!(send);
    assert!(futures::poll!(&mut send).is_pending());
    let before = session.head();
    input.drain(&mut session, None);
    drop(input);
    assert!(matches!(
        send.now_or_never(),
        Some(Err(SteeringError::Session(SessionError::NoEpoch)))
    ));
    assert_eq!(session.head(), before);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(24))]
    #[test]
    fn only_the_processed_prefix_of_a_saturated_writer_queue_has_results(
        (capacity, completed) in (1_usize..8).prop_flat_map(|n| (proptest::strategy::Just(n), 0..=n))
    ) {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (tx, commands) = mpsc::channel(capacity);
            let handle = Steering(tx);
            let mut input = RunInput { handle: handle.clone(), commands, ..RunInput::default() };
            let mut writer = session();
            let mut requests = Vec::new();
            for index in 0..capacity + 2 {
                let mut request = Box::pin(handle.with_writer(move |_| index));
                assert!(futures::poll!(&mut request).is_pending());
                requests.push(request);
            }
            for _ in 0..completed {
                let command = input.commands.try_recv().unwrap();
                input.apply(&mut writer, None, command);
            }
            drop(input);
            for (i, request) in requests.into_iter().enumerate() {
                let ack = request.now_or_never().expect("no live receiver");
                if i < completed {
                    assert_eq!(ack.unwrap(), i);
                } else {
                    assert!(matches!(ack, Err(SteeringError::RunEnded)));
                }
            }
        });
    }
}
