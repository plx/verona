//! Exercise explicit mentions against the confined local backend and a fixture HTTP server (#169).

use proptest::prelude::*;
use std::{
    fs,
    path::{Path, PathBuf},
};
use verona_content::block::{ContentBlock, MediaSource};
use verona_exec::{env::Environment, local::LocalEnvironment};
use verona_model::id::{IdGen, SessionId, SystemIdGen};
use verona_prompt::attachments::{
    Attachment, AttachmentError, AttachmentLimits, AttachmentResolver, Mention, Origin,
};
use verona_types::{LineNumber, LineRange};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, path},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "verona-attachments-{}",
            SystemIdGen.next_id::<SessionId>()
        ));
        fs::create_dir(&root).expect("create attachment fixture");
        Self(root)
    }
    fn environment(&self) -> LocalEnvironment {
        LocalEnvironment::new(&self.0).expect("confined fixture environment")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn text(attachment: &Attachment, n: usize) -> &str {
    match &attachment.blocks[n] {
        ContentBlock::Text(text) => &text.text,
        other => panic!("expected text, got {other:?}"),
    }
}

#[tokio::test]
async fn files_selections_and_directories_keep_provenance_and_freeze_included_bytes() {
    let fixture = Fixture::new();
    let env = fixture.environment();
    let resolver = AttachmentResolver::new(&env, AttachmentLimits::default()).unwrap();
    fs::write(
        fixture.0.join("greeting.txt"),
        b"first\r\nsecond\r\nthird\r\n",
    )
    .unwrap();
    fs::create_dir(fixture.0.join("other")).unwrap();
    let mention: Mention = "@greeting.txt".parse().unwrap();
    let file = resolver.resolve(&mention).await.unwrap();
    assert_eq!(file.mention, mention);
    assert_eq!(
        file.origin,
        Origin::Workspace {
            environment: env.id().to_string(),
            path: env.resolve(Path::new("greeting.txt")).unwrap()
        }
    );
    assert_eq!(
        file.source_digest.as_deref(),
        Some(
            blake3::hash(b"first\r\nsecond\r\nthird\r\n")
                .to_hex()
                .as_str()
        )
    );
    assert!(text(&file, 0).contains("greeting.txt"));
    assert_eq!(text(&file, 1), "first\nsecond\nthird\n");
    assert!(!file.truncated);
    let selected = resolver
        .resolve(&"greeting.txt#L2-L3".parse().unwrap())
        .await
        .unwrap();
    assert!(text(&selected, 0).contains("#L2-L3"));
    assert_eq!(text(&selected, 1), "second\nthird\n");
    assert!(matches!(
        resolver.resolve(&"greeting.txt#L9".parse().unwrap()).await,
        Err(AttachmentError::Range)
    ));
    let directory = resolver.resolve(&".".parse().unwrap()).await.unwrap();
    assert_eq!(text(&directory, 1), "\"greeting.txt\"\n\"other\"/\n");
    let encoded = serde_json::to_vec(&file).unwrap();
    fs::remove_file(fixture.0.join("greeting.txt")).unwrap();
    assert_eq!(
        serde_json::from_slice::<Attachment>(&encoded).unwrap(),
        file
    );
    assert!(
        resolver
            .resolve(&"../outside".parse().unwrap())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn inline_images_and_pdf_documents_remain_native_and_oversize_media_is_omitted() {
    let fixture = Fixture::new();
    let env = fixture.environment();
    let data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDRfixture";
    fs::write(fixture.0.join("image.dat"), data).unwrap();
    fs::write(fixture.0.join("doc"), b"%PDF-1.7\nfixture").unwrap();
    let resolver = AttachmentResolver::new(&env, AttachmentLimits::default()).unwrap();
    let image = resolver
        .resolve(&"image.dat".parse().unwrap())
        .await
        .unwrap();
    assert!(
        matches!(&image.blocks[1],ContentBlock::Image(image) if matches!(&image.source,MediaSource::Base64{media_type,data} if media_type=="image/png" && data.starts_with("iVBOR")))
    );
    let pdf = resolver.resolve(&"doc".parse().unwrap()).await.unwrap();
    assert!(
        matches!(&pdf.blocks[1],ContentBlock::Document(doc) if matches!(&doc.source,MediaSource::Base64{media_type,..} if media_type=="application/pdf"))
    );
    let limited = AttachmentResolver::new(
        &env,
        AttachmentLimits {
            source_bytes: 12,
            ..Default::default()
        },
    )
    .unwrap();
    let omitted = limited
        .resolve(&"image.dat".parse().unwrap())
        .await
        .unwrap();
    assert!(omitted.truncated);
    assert_eq!(omitted.blocks.len(), 1);
    assert_eq!(omitted.source_digest, None);
    assert!(text(&omitted, 0).contains("was omitted"));
    assert_eq!(
        env.read_prefix(Path::new("image.dat"), 3).await.unwrap(),
        &data[..3]
    );
}

#[tokio::test]
async fn bounded_text_and_directory_previews_report_what_the_user_actually_attached() {
    let fixture = Fixture::new();
    let env = fixture.environment();
    fs::write(fixture.0.join("a"), "a🐦b").unwrap();
    fs::write(fixture.0.join("b"), "b").unwrap();
    let limited = AttachmentResolver::new(
        &env,
        AttachmentLimits {
            source_bytes: 3,
            text_bytes: 10,
            directory_entries: 1,
        },
    )
    .unwrap();
    let limited_file = limited.resolve(&"a".parse().unwrap()).await.unwrap();
    assert!(limited_file.truncated);
    assert_eq!(text(&limited_file, 1), "a");
    let zero = env.read_dir_prefix(Path::new("."), 0).await.unwrap();
    assert_eq!(zero.entries, []);
    assert!(zero.truncated);
    let exact = env.read_dir_prefix(Path::new("."), 2).await.unwrap();
    assert_eq!(exact.entries.len(), 2);
    assert!(!exact.truncated);
    let list = limited.resolve(&".".parse().unwrap()).await.unwrap();
    assert!(list.truncated);
    assert!(text(&list, 0).contains("Showing 1 of the directory's entries"));
    assert!(matches!(text(&list, 1), "\"a\"\n" | "\"b\"\n"));
}

#[tokio::test]
async fn explicit_urls_are_fetched_once_with_original_and_effective_provenance() {
    let server = MockServer::start().await;
    Mock::given(path("/start"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/body"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/body"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("small fixture response"))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let env = fixture.environment();
    let resolver = AttachmentResolver::new(
        &env,
        AttachmentLimits {
            source_bytes: 9,
            ..Default::default()
        },
    )
    .unwrap();
    let mention: Mention = format!("{}/start", server.uri()).parse().unwrap();
    let fetched = resolver.resolve(&mention).await.unwrap();
    assert_eq!(fetched.mention, mention);
    assert_eq!(
        fetched.origin,
        Origin::Remote {
            url: format!("{}/body", server.uri())
        }
    );
    assert_eq!(text(&fetched, 1), "small fix");
    assert!(fetched.truncated);
    drop(server);
    assert_eq!(
        serde_json::from_slice::<Attachment>(&serde_json::to_vec(&fetched).unwrap()).unwrap(),
        fetched
    );
}

#[tokio::test]
async fn url_fetches_send_the_verona_user_agent_and_recheck_every_redirect() {
    let server = MockServer::start().await;
    Mock::given(path("/identified"))
        .and(header("user-agent", verona_provider::http::USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_bytes("identified fixture"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/credentials"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", "http://user:pass@127.0.0.1:9/elsewhere"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let env = fixture.environment();
    let resolver = AttachmentResolver::new(&env, AttachmentLimits::default()).unwrap();
    let mention: Mention = format!("{}/identified", server.uri()).parse().unwrap();
    let fetched = resolver.resolve(&mention).await.unwrap();
    assert_eq!(text(&fetched, 1), "identified fixture");
    let mention: Mention = format!("{}/credentials", server.uri()).parse().unwrap();
    let error = resolver.resolve(&mention).await.unwrap_err();
    assert!(
        matches!(&error, AttachmentError::Http(e) if e.is_redirect()),
        "{error:?}"
    );
}

#[test]
fn rejects_invalid_urls_and_ranges_and_preserves_literal_hashes() {
    for value in [
        "",
        "@",
        "s#L0",
        "s#L3-L2",
        "s#L1-L",
        "https://user:password@example.org/",
        "ftp://example.org/",
    ] {
        assert!(value.parse::<Mention>().is_err(), "{value}");
    }
    for value in ["s#L0", "s#L5-L2", "s#L0-L3", "s#L2-L0", "s#L1-L", "#L3"] {
        assert!(
            matches!(value.parse::<Mention>(), Err(AttachmentError::Range)),
            "{value}"
        );
    }
    assert_eq!(
        "a#Log.md".parse::<Mention>().unwrap(),
        Mention::Path {
            path: "a#Log.md".into()
        }
    );
}

fn lines(start: u64, end: u64) -> LineRange {
    let line = |number| LineNumber::new(number).expect("a test line number is at least 1");
    LineRange::new(line(start), line(end)).expect("a test range is in order")
}

#[test]
fn a_selection_keeps_its_recorded_json_and_checks_its_range_when_read() {
    // A frozen `Attachment` object holds its mention in this form.
    let recorded =
        serde_json::json!({"kind": "selection", "path": "src/a.rs", "start": 2, "end": 7});
    let parsed: Mention = "@src/a.rs#L2-L7".parse().unwrap();
    assert_eq!(
        parsed,
        Mention::Selection {
            path: "src/a.rs".into(),
            lines: lines(2, 7),
        }
    );
    assert_eq!(serde_json::to_value(&parsed).unwrap(), recorded);
    assert_eq!(
        serde_json::to_string(&parsed).unwrap(),
        r#"{"kind":"selection","path":"src/a.rs","start":2,"end":7}"#
    );
    assert_eq!(serde_json::from_value::<Mention>(recorded).unwrap(), parsed);
    let single: Mention = "src/a.rs#L4".parse().unwrap();
    assert_eq!(
        serde_json::to_value(&single).unwrap(),
        serde_json::json!({"kind": "selection", "path": "src/a.rs", "start": 4, "end": 4})
    );
    for (start, end) in [(0, 3), (0, 0), (5, 2)] {
        let invalid = serde_json::json!({"kind": "selection", "path": "src/a.rs", "start": start, "end": end});
        assert!(
            serde_json::from_value::<Mention>(invalid).is_err(),
            "{start}-{end}"
        );
    }
}

proptest! {
    #[test]
    fn selected_ranges_round_trip(start in 1u64..10000, count in 0u64..1000) {
        let end = start+count;
        let parsed = format!("@src/file.rs#L{start}-L{end}").parse::<Mention>().unwrap();
        prop_assert_eq!(&parsed, &Mention::Selection{path:"src/file.rs".into(), lines: lines(start, end)});
        let json = serde_json::to_string(&parsed).unwrap();
        prop_assert_eq!(&json, &format!(r#"{{"kind":"selection","path":"src/file.rs","start":{start},"end":{end}}}"#));
        prop_assert_eq!(serde_json::from_str::<Mention>(&json).unwrap(), parsed);
    }
}
