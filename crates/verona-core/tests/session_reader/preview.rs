//! A current rendering never substitutes for a frozen request (#623).

use super::*;
use std::{sync::mpsc, time::Duration};
use verona_core::{
    api::PreviewError,
    prepare::{PrepareError, entry_of},
};
use verona_provider::request::{SystemBlock, ToolChoice};
use verona_store::objects::{Object, ObjectError, ObjectMeta, ObjectStore, PutOutcome};
use verona_types::{Blake3Digest, MediaType};

#[test]
fn previews_and_historical_inputs_are_independent() {
    let (env, mut agent) = session(Script::new().turn(Turn::new().text("Recorded output.")));
    let reader = agent.session().reader();
    let adapter = ScriptedProvider::new(Script::new());
    let config = ModelConfig::new("demo");
    assert!(matches!(
        reader.preview(&config, &adapter),
        Err(PreviewError::NoContext)
    ));
    agent
        .submit(&Item::text(Role::User, "First input."))
        .unwrap();
    let state = reader.state().unwrap();
    let first = reader.preview(&config, &adapter).unwrap();
    assert_eq!(Some(first.as_of_seq), state.applied_through_seq);
    assert_eq!(Some(first.head_revision_id), state.head_revision_id);
    assert_eq!(Some(first.epoch_id), state.epoch_id);
    let source = &first.lowered.source_map.resolve("/items/0").unwrap().source;
    assert_eq!(
        entry_of(source),
        state
            .context
            .head()
            .unwrap()
            .iter_rev()
            .next()
            .map(verona_model::entry::ContextEntry::id)
    );
    assert_eq!(reader.state().unwrap(), state);

    block_on(agent.run()).unwrap();
    let state = reader.state().unwrap();
    let input = &state.invocations.records().next().unwrap().input;
    let archived = reader.object(input.request_ref).unwrap();
    assert_eq!(archived.bytes, first.lowered.body);
    let alternate = ModelConfig::new("alternate");
    let second = reader.preview(&alternate, &adapter).unwrap();
    assert!(second.as_of_seq > first.as_of_seq);
    assert_ne!(second.head_revision_id, first.head_revision_id);
    assert_eq!(second.lowered.model, alternate.model);
    assert!(
        std::str::from_utf8(&second.lowered.body)
            .unwrap()
            .contains("Recorded output.")
    );
    let original = reader.preview(&config, &adapter).unwrap();
    assert_eq!(original.head_revision_id, second.head_revision_id);
    assert_ne!(original.lowered.body, second.lowered.body);
    assert_eq!(reader.state().unwrap(), state);
    drop(agent);

    let cold = SessionReader::open(&env, reader.id()).unwrap();
    assert_eq!(cold.preview(&alternate, &adapter).unwrap(), second);
    assert_eq!(
        cold.object(input.request_ref).unwrap().bytes,
        archived.bytes
    );
    assert_eq!(adapter.requests().len(), 0);
}

#[test]
fn an_empty_session_and_an_invalid_tool_choice_fail_without_writes() {
    let objects = Arc::new(MemoryObjectStore::new());
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::<MemoryObjectStore>::clone(&objects),
    );
    let mut writer = Session::create(env).unwrap();
    let reader = writer.reader();
    let adapter = ScriptedProvider::new(Script::new());
    let mut config = ModelConfig::new("demo");
    assert!(matches!(
        reader.preview(&config, &adapter),
        Err(PreviewError::NoContext)
    ));
    let mut preamble = RequestPreamble::default();
    preamble.push_system(SystemBlock::new("policy", "Recorded instructions."));
    writer.start_epoch(&preamble).unwrap();
    writer
        .receive_user_message(&Item::text(Role::User, "Hello"))
        .unwrap();
    let count = objects.len();
    let preview = reader.preview(&config, &adapter).unwrap();
    assert!(
        std::str::from_utf8(&preview.lowered.body)
            .unwrap()
            .contains("Recorded instructions.")
    );
    config.tool_choice = ToolChoice::Tool {
        name: "unregistered".into(),
    };
    assert!(matches!(
        reader.preview(&config, &adapter),
        Err(PreviewError::Prepare(PrepareError::Lower(_)))
    ));
    assert_eq!(objects.len(), count);
    assert_eq!(reader.state().unwrap(), *writer.state());
    assert_eq!(adapter.requests().len(), 0);
}

// Stop the reader on its first object lookup, after journal replay, so a
// second input lands at a known point without timing assumptions.
struct PausedReads {
    store: Arc<dyn ObjectStore>,
    gate: std::sync::Mutex<Option<mpsc::Sender<mpsc::Sender<()>>>>,
}

impl ObjectStore for PausedReads {
    fn put(&self, _: &MediaType, _: &[u8]) -> Result<PutOutcome, ObjectError> {
        panic!("a preview must not write to the object store")
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "a test double fails the test instead of returning an error to the code under test"
    )]
    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        let gate = self.gate.lock().expect("read gate").take();
        if let Some(started) = gate {
            let (resume, wait) = mpsc::channel();
            started.send(resume).expect("notify writer");
            wait.recv_timeout(Duration::from_secs(10))
                .expect("writer resumed the read");
        }
        self.store.get(digest)
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        self.store.meta(digest)
    }

    fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
        self.store.exists(digest)
    }
}

#[test]
fn a_commit_during_materialization_belongs_to_the_next_read() {
    let (mut env, mut agent) = session(Script::new());
    let adapter = ScriptedProvider::new(Script::new());
    let config = ModelConfig::new("demo");
    agent.submit(&Item::text(Role::User, "Initial")).unwrap();
    let expected = agent.session().reader().preview(&config, &adapter).unwrap();
    let (started, paused) = mpsc::channel();
    env.store = Arc::new(PausedReads {
        store: env.store,
        gate: std::sync::Mutex::new(Some(started)),
    });
    let reader = SessionReader::open(&env, agent.session().id()).unwrap();
    std::thread::scope(|scope| {
        let work = scope.spawn(|| reader.preview(&config, &adapter).unwrap());
        let resume = paused.recv_timeout(Duration::from_secs(10)).unwrap();
        agent.submit(&Item::text(Role::User, "Concurrent")).unwrap();
        resume.send(()).unwrap();
        assert_eq!(work.join().unwrap(), expected);
    });
    let later = reader.preview(&config, &adapter).unwrap();
    assert!(later.as_of_seq > expected.as_of_seq);
    assert_ne!(later.head_revision_id, expected.head_revision_id);
    assert!(
        std::str::from_utf8(&later.lowered.body)
            .unwrap()
            .contains("Concurrent")
    );
    assert_eq!(reader.state().unwrap(), *agent.session().state());
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(32))]
    #[test]
    fn each_selected_input_keeps_its_source_after_reopen(
        texts in proptest::collection::vec("[^\\p{C}]{1,45}", 1..7),
    ) {
        let (env, mut agent) = session(Script::new());
        let adapter = ScriptedProvider::new(Script::new());
        let config = ModelConfig::new("demo");
        for text in &texts {
            agent.submit(&Item::text(Role::User, text)).unwrap();
        }
        let reader = agent.session().reader();
        let preview = reader.preview(&config, &adapter).unwrap();
        let state = agent.session().state();
        let entries = state.context.head().unwrap().entries();
        proptest::prop_assert_eq!(entries.len(), texts.len());
        for (index, entry) in entries.iter().enumerate() {
            let from = preview.lowered.source_map.resolve(&format!("/items/{index}")).unwrap();
            proptest::prop_assert_eq!(entry_of(&from.source), Some(entry.id()));
        }
        drop(agent);
        let cold = SessionReader::open(&env, reader.id()).unwrap();
        proptest::prop_assert_eq!(preview, cold.preview(&config, &adapter).unwrap());
    }
}
