//! Losing the journal head between file replacement and settlement (#262).

use super::*;
use verona_model::event::EventKind;
use verona_model::id::SessionId;
use verona_store::journal::{Appended, JournalError, NewEvent, StoredEvent, WithinAppend};

struct ConcurrentWriter {
    db: Arc<ProjectStore>,
    session_id: SessionId,
    file: PathBuf,
}

impl Journal for ConcurrentWriter {
    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        self.db.head(session)
    }

    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        self.db.read(session, after)
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "a test double fails the test instead of returning an error to the code under test"
    )]
    fn append_with(
        &self,
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        if events.iter().any(|e| e.kind == EventKind::OperationStarted) {
            assert_eq!(fs::read(&self.file).unwrap(), b"edited");
        }
        if events
            .iter()
            .any(|e| e.kind == EventKind::OperationCompleted)
        {
            assert_eq!(fs::read(&self.file).unwrap(), b"original");
            let env = SessionEnv::new(
                Arc::<ProjectStore>::clone(&self.db),
                Arc::<FsObjectStore>::clone(self.db.objects()),
            );
            let mut writer = Session::open(env, self.session_id).unwrap();
            let active = writer.state().operations.outstanding().next().unwrap();
            assert_eq!(active.state, OperationState::Running);
            writer
                .receive_user_message(&Item::text(Role::User, "Continue."))
                .unwrap();
        }
        self.db.append_with(session, expected_head, events, within)
    }
}

#[test]
fn an_unsettled_restore_is_reconciled_without_repeating_file_writes() {
    let project = Project::new();
    let mut host = project.files();
    let mut s = project.start();
    let id = s.id();
    let file = project.root.join("drawing");
    fs::write(&file, "original").unwrap();
    let cut = host.checkpoint(&mut s, None).unwrap();
    fs::write(&file, "edited").unwrap();
    let db = project.open("journal");
    let writer = ConcurrentWriter {
        db: Arc::clone(&db),
        session_id: id,
        file: file.clone(),
    };
    let env = SessionEnv::new(Arc::new(writer), Arc::<FsObjectStore>::clone(db.objects()));
    let mut competing = Session::open(env, id).unwrap();
    let Err(CheckpointsError::Unsettled {
        operation,
        restore: None,
        source: SessionError::HeadMoved { .. },
    }) = host.restore(&mut competing, cut.checkpoint.id)
    else {
        panic!("expected a lost settlement");
    };
    assert_eq!(fs::read(&file).unwrap(), b"original");
    fs::write(&file, "more work").unwrap();
    let mut reopened = Session::open(project.env(), id).unwrap();
    crate::recovery::reconcile(&mut reopened).unwrap();
    let record = reopened.state().operations.get(operation).unwrap();
    assert_eq!(record.state, OperationState::Unknown);
    assert!(record.result_ref.is_none());
    assert_eq!(fs::read(&file).unwrap(), b"more work");
}
