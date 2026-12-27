//! Literal reader selection and tracker coverage (#1594).

use verona_tools::result::{EffectCertainty, ExecutionStatus, SourceCompleteness};
use verona_types::Blake3Digest;

use super::*;

impl Fixture {
    async fn select(&self, args: Value) -> ToolResult {
        self.tool.matches(&self.ctx, args).await.unwrap()
    }
}

#[tokio::test]
async fn hits_three_five_ten_merge_inclusive_windows_and_preserve_source() {
    let fx = Fixture::new();
    let text = "1\n2\r\ncat cat\n4\rdog cat\n6\n7\n8\n9\n🐕";
    fx.write("file", text);
    let result = fx
        .select(json!({
            "path":"file", "patterns":["cat","cat","dog","🐕"], "before":1, "after":1
        }))
        .await;
    assert_eq!(
        result.observation().execution,
        Some((ExecutionStatus::Success, EffectCertainty::Known))
    );
    assert_eq!(
        result.observation().completeness,
        SourceCompleteness::Complete
    );
    let version = Blake3Digest::of(text.as_bytes());
    assert_eq!(result.observation().version, Some(version));
    assert_eq!(result.content, []);
    assert_eq!(
        result.structured.unwrap(),
        json!({
            "path":"file", "source_version":version, "scan_complete":true, "source_stable":true,
            "scanned_lines":10,
            "windows":[
                {"start_line":2,"end_line":6,"match_lines":[3,5],"text":"2\r\ncat cat\n4\rdog cat\n6\n"},
                {"start_line":9,"end_line":10,"match_lines":[10],"text":"9\n🐕"},
            ]
        })
    );
    assert_eq!(fx.record("file").unwrap().range, ReadRange::MatchWindows);
}

#[tokio::test]
async fn defaults_are_zero_adjacent_hits_stay_separate_and_context_clamps_at_both_ends() {
    let fx = Fixture::new();
    fx.write("file", "a.*\na.*\nxxx\nA.*\n");
    let args = json!({"path":"file", "patterns":["a.*"]});
    let single = fx.select(args.clone()).await.structured.unwrap();
    assert_eq!(
        single["windows"],
        json!([
            {"start_line":1,"end_line":1,"match_lines":[1],"text":"a.*\n"},
            {"start_line":2,"end_line":2,"match_lines":[2],"text":"a.*\n"},
        ])
    );
    let mut large = args.clone();
    large["before"] = json!(usize::MAX);
    large["after"] = json!(usize::MAX);
    let merged = fx.select(large).await.structured.unwrap();
    assert_eq!(
        merged["windows"],
        json!([
            {"start_line":1,"end_line":4,"match_lines":[1,2],"text":"a.*\na.*\nxxx\nA.*\n"}
        ])
    );
    let mut after = args;
    after["after"] = json!(1);
    let overlapping = fx.select(after).await.structured.unwrap();
    assert_eq!(overlapping["windows"][0]["match_lines"], json!([1, 2]));
    assert_eq!(overlapping["windows"][0]["end_line"], 3);
}

#[tokio::test]
async fn complete_misses_and_a_stopped_scan_never_license_an_unseen_edit() {
    let fx = Fixture::new();
    for (text, lines) in [("", 0), ("ABC\n", 1)] {
        fx.write("file", text);
        let result = fx.select(json!({"path":"file","patterns":["abc"]})).await;
        assert_eq!(
            result.observation().completeness,
            SourceCompleteness::Complete
        );
        let value = result.structured.unwrap();
        assert_eq!(value["windows"], json!([]));
        assert_eq!(value["scanned_lines"], lines);
        assert_eq!(value["scan_complete"], true);
        assert!(fx.record("file").is_none());
    }
    fx.write("file", format!("{}abc", "\n".repeat(65_536)));
    let result = fx.select(json!({"path":"file","patterns":["abc"]})).await;
    assert_eq!(
        result.observation().completeness,
        SourceCompleteness::Incomplete
    );
    let value = result.structured.unwrap();
    assert_eq!(value["windows"], json!([]));
    assert_eq!(value["scan_complete"], false);
    assert_eq!(value["scanned_lines"], 65_536);
    assert_eq!(value["source_stable"], true);
    assert!(fx.record("file").is_none());
}

#[tokio::test]
async fn a_hit_on_the_last_permitted_line_can_complete_the_scan() {
    let fx = Fixture::new();
    fx.write("file", format!("{}abc\n", "\n".repeat(65_535)));
    let result = fx.select(json!({"path":"file","patterns":["abc"]})).await;
    assert_eq!(
        result.observation().completeness,
        SourceCompleteness::Complete
    );
    let value = result.structured.unwrap();
    assert_eq!(value["scan_complete"], true);
    assert_eq!(value["scanned_lines"], 65_536);
    assert_eq!(
        value["windows"],
        json!([{"start_line":65_536,"end_line":65_536,"match_lines":[65_536],"text":"abc\n"}])
    );
}

#[tokio::test]
async fn a_budget_stop_preserves_only_whole_lines_and_no_unscanned_hits() {
    for limits in [
        ReadLimits {
            max_lines: 1,
            ..ReadLimits::default()
        },
        ReadLimits {
            max_bytes: ByteSize::new(3),
            ..ReadLimits::default()
        },
        ReadLimits {
            max_line_chars: 1,
            ..ReadLimits::default()
        },
    ] {
        let fx = Fixture::with_limits(limits);
        fx.write("file", "x\nxx\nx\n");
        let result = fx
            .select(json!({"path":"file","patterns":["x"],"after":1}))
            .await;
        assert_eq!(
            result.observation().completeness,
            SourceCompleteness::Incomplete
        );
        let value = result.structured.unwrap();
        assert_eq!(value["scanned_lines"], 1);
        assert_eq!(
            value["windows"],
            json!([
                {"start_line":1,"end_line":1,"match_lines":[1],"text":"x\n"}
            ])
        );
        assert_eq!(fx.record("file").unwrap().range, ReadRange::MatchWindows);
    }
}

#[tokio::test]
async fn changed_content_invalidates_a_full_read_and_a_later_default_restores_it() {
    let fx = Fixture::new();
    let args = json!({"path":"file","patterns":["needle"]});
    fx.write("file", "needle\nother\n");
    let _ = fx.read(json!({"path":"file"})).await;
    let old = fx.record("file").unwrap();
    let _ = fx.select(args.clone()).await;
    assert_eq!(fx.record("file").unwrap().range, ReadRange::Full);
    fx.write("file", "NEEDLE\nother\n");
    let miss = fx.select(args.clone()).await.structured.unwrap();
    assert_eq!(miss["windows"], json!([]));
    assert!(fx.record("file").unwrap().stale);
    fx.write("file", "needle\nnew\n");
    let _ = fx.select(args.clone()).await;
    let partial = fx.record("file").unwrap();
    assert!(!partial.range.is_full());
    assert_ne!(partial.snapshot.digest, old.snapshot.digest);
    assert!(
        fx.tool
            .tracker()
            .check_write(&fx.resolved("file"), "file", Some(&old.snapshot))
            .is_err()
    );
    let (default, matching) = tokio::join!(fx.read(json!({"path":"file"})), fx.select(args));
    assert_eq!(default.joined_text(), "1\tneedle\n2\tnew");
    assert_eq!(
        matching.structured.unwrap()["windows"][0]["text"],
        "needle\n"
    );
    assert_eq!(fx.record("file").unwrap().range, ReadRange::Full);
    assert_eq!(
        fx.read(json!({"path":"file"})).await.joined_text(),
        default.joined_text()
    );
}

#[tokio::test]
async fn invalid_unsupported_and_oversize_sources_are_refused_without_tracking() {
    let fx = Fixture::with_limits(ReadLimits {
        file: FileLimits {
            max_text_bytes: ByteSize::new(64),
        },
        ..ReadLimits::default()
    });
    for (name, text) in [
        ("binary", b"hi\0there".as_slice()),
        ("lossy", b"\xef\xbb\xbfX\xffY"),
        ("legacy", b"\x80\xe8"),
        ("utf16", b"\xff\xfex\0"),
        ("image.png", b"text"),
        ("pdf", b"%PDF-1.4"),
        ("book.ipynb", b"{}"),
        ("large", &[b'a'; 65]),
    ] {
        fx.write(name, text);
        let result = fx.select(json!({"path":name,"patterns":["a"]})).await;
        assert!(result.is_error, "{name}");
        assert!(result.structured.is_none());
        assert_eq!(
            result.observation().execution,
            Some((ExecutionStatus::DomainFailure, EffectCertainty::Known))
        );
        assert!(fx.record(name).is_none());
    }
}

#[tokio::test]
async fn the_last_of_32_patterns_can_match_1024_multibyte_characters() {
    let fx = Fixture::new();
    let literal = "🐕".repeat(1024);
    fx.write("file", format!("miss\n{literal}\n"));
    let mut patterns = vec!["absent"; 31];
    patterns.push(&literal);
    let value = fx
        .select(json!({"path": "file", "patterns": patterns}))
        .await
        .structured
        .unwrap();
    assert_eq!(value["scan_complete"], true);
    assert_eq!(
        value["windows"],
        json!([{"start_line":2, "end_line":2, "match_lines":[2], "text":format!("{literal}\n")}])
    );
}

#[tokio::test]
async fn empty_patterns_extra_fields_and_invalid_counts_are_refused_before_reading() {
    let fx = Fixture::new();
    let mut cases = vec![
        json!({"patterns":[]}),
        json!({"patterns":["ok",""]}),
        json!({"patterns":["a"],"before":-1}),
        json!({"patterns":["ok"],"after":null}),
        json!({"patterns":["ok"],"mode":"default"}),
        json!({"patterns":["x".repeat(1025)]}),
        json!({"patterns":["🐕".repeat(1025)]}),
        json!({"patterns":vec!["x";33]}),
    ];
    for args in &mut cases {
        args["path"] = json!("missing");
        assert!(matches!(
            fx.tool.matches(&fx.ctx, args.take()).await,
            Err(ToolError::InvalidArguments { .. })
        ));
    }
    fx.ctx.cancellation().cancel();
    assert_eq!(
        fx.tool
            .matches(&fx.ctx, json!({"path":"anything","patterns":["p"]}))
            .await
            .unwrap_err(),
        ToolError::Cancelled
    );
    assert!(fx.tool.tracker().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_new_intermediate_link_can_revoke_the_same_selection() {
    use std::os::unix::fs::symlink;

    let fx = with_ignore_files();
    let middle = fx.dir.path().join("middle");
    symlink("middle", fx.dir.path().join("selected")).unwrap();
    symlink("debug.log", &middle).unwrap();
    symlink("../debug.log", fx.dir.path().join("secrets/out")).unwrap();
    let args = json!({"path":"selected","patterns":["started"]});
    let value = fx.select(args.clone()).await.structured.unwrap();
    assert_eq!(value["windows"][0]["text"], "started\n");

    // The caller and final file are unchanged. Only the new hop is hidden.
    std::fs::remove_file(&middle).unwrap();
    symlink("secrets/out", &middle).unwrap();
    let denied = fx.tool.matches(&fx.ctx, args).await.unwrap_err();
    assert!(matches!(denied, ToolError::PermissionDenied { .. }));
    let text = denied.into_result().joined_text();
    assert!(text.contains("selected"));
    assert!(!text.contains("secrets"));
    assert!(!text.contains("debug.log"));
}

#[tokio::test]
async fn direct_and_indirect_exclusions_match_the_default_refusal() {
    let fx = with_ignore_files();
    let paths = ["secrets/key.txt", "secrets/missing", "server.pem"];
    #[cfg(unix)]
    let paths = {
        use std::os::unix::fs::symlink;
        symlink("../debug.log", fx.dir.path().join("secrets/out")).unwrap();
        symlink("secrets/out", fx.dir.path().join("through")).unwrap();
        symlink("secrets/key.txt", fx.dir.path().join("alias")).unwrap();
        [paths[0], paths[1], paths[2], "through", "alias"]
    };
    for path in paths {
        let result = fx
            .tool
            .matches(&fx.ctx, json!({"path":path,"patterns":["started"]}))
            .await
            .unwrap_err();
        assert!(matches!(result, ToolError::PermissionDenied { .. }));
        assert_eq!(
            result.into_result().joined_text(),
            fx.read(json!({"path":path})).await.joined_text()
        );
    }
    assert!(fx.tool.tracker().is_empty());
}
