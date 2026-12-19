//! Restore a real engine journal into an empty project store (#265).

use super::*;
use verona_store::journal::Journal;
use verona_testkit::scripted::Matcher;

#[tokio::test]
async fn restore_replays_attachments_and_supports_an_independent_next_turn() {
    let fixture = Fixture::new();
    let storage = fixture.root.join("data");
    let db = || ProjectStore::open(&storage, Arc::new(ModelIndexer)).unwrap();
    let engine = fixture
        .builder(Script::new().turn(Turn::new().text("first reply")))
        .build();
    let handle = engine.open(start()).await.unwrap();
    let id = handle.id();
    let path = fixture.root.join("project.txt");
    std::fs::write(&path, "original attachment").unwrap();
    let original = ClientCommand::new(
        "attachment",
        Command::SendMessage {
            session: id,
            content: vec![InputPart::Attachment {
                reference: "project.txt".into(),
            }],
        },
    );
    handle.submit(original.clone()).await.unwrap();
    handle.wait_idle().await.unwrap();
    let state = handle.reader().state().unwrap();
    let stream = handle.reader().subscribe(Seq::ZERO).unwrap();
    drop(handle);
    drop(engine);
    let replay = stream.try_collect::<Vec<_>>().await.unwrap();
    let source = db();
    let rows = source.read_events(&id, Seq::ZERO).unwrap();
    let mut bundle = Vec::new();
    source.export_session(id, &mut bundle).unwrap();
    drop(source);
    std::fs::remove_file(path).unwrap();
    std::fs::rename(&storage, fixture.root.join("original-data")).unwrap();

    let destination = db();
    assert_eq!(destination.import_session(&bundle[..]).unwrap(), state);
    assert_eq!(destination.read_events(&id, Seq::ZERO).unwrap(), rows);
    drop(destination);
    let provider = ScriptedProvider::new(
        Script::new().turn(
            Turn::new()
                .expect(Matcher::contains_text("original attachment"))
                .expect(Matcher::contains_text("first reply"))
                .text("restored reply"),
        ),
    );
    let engine = fixture.builder_with_provider(provider.clone()).build();
    let handle = engine.open(start()).await.unwrap();
    assert_eq!(id, handle.id());
    let stream = handle.reader().subscribe(Seq::ZERO).unwrap();
    // Repeating the imported command must use its recorded receipt even
    // though the local attachment is now gone.
    handle.submit(original).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    assert_eq!(
        handle
            .reader()
            .state()
            .unwrap()
            .invocations
            .records()
            .count(),
        2
    );
    drop(handle);
    drop(engine);
    let restored: Vec<_> = stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(&restored[..replay.len()], replay);
    let original =
        ProjectStore::open(fixture.root.join("original-data"), Arc::new(ModelIndexer)).unwrap();
    assert_eq!(original.load_session(id).unwrap(), state);
}
