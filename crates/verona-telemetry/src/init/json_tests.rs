//! Sink redaction and checked event projections (#1148, #1162, #1065, #1074).

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use verona_log as vl;
use verona_types::BilledTokens;
use verona_types::secret::{REDACTED, Secret};

use super::tests::capture;
use super::{ContentSummary, FileSink, LogConfig, LogFormat, Redact, SecretList};

fn json_sinks(redactor: Arc<dyn Redact>, emit: impl FnOnce()) -> [Value; 2] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let config = LogConfig {
        stderr: Some(LogFormat::Json),
        file: Some(FileSink::json(&path)),
        redactor: Some(redactor),
        ..LogConfig::default()
    };
    let writer = capture(&config, None, emit);
    [writer, std::fs::read_to_string(path).unwrap()].map(|line| {
        assert_eq!(line.lines().count(), 1);
        assert!(line.ends_with('\n'));
        serde_json::from_str(&line).expect("one JSON record")
    })
}

#[test]
fn registering_a_log_escape_does_not_change_tool_or_decision_text() {
    let secrets = SecretList::new();
    let raw = "x\"q\ntail";
    let projection = r#"x"q\ntail"#;
    assert!(secrets.add_credential(&Secret::new(raw)));
    assert_eq!(secrets.redact(raw), REDACTED);
    assert_eq!(secrets.redact_human(projection), REDACTED);
    assert_eq!(secrets.redact(projection), projection);
    assert!(!secrets.contains_bytes(projection.as_bytes()));
}

// Synthetic public labels collide with a registered credential. The checked
// facade escapes controls before either formatter sees the text.
fn checked_collisions(format: LogFormat) -> String {
    #[derive(verona_log::Loggable)]
    #[loggable(public, reason = "Fixed test labels for the line scrubber")]
    struct Label(&'static str);

    let labels = [
        "x!", // Short credentials still require an explicit match.
        "x\n",
        "probe-plain", // Control case for the existing literal match.
        "probe\nline",
        "probe\"q\\tail\nend\u{1}",
        "probe\"q\\tail",
        "probe\\tail\u{202e}end",
    ];
    let secrets = Arc::new(SecretList::new());
    for label in labels {
        assert!(secrets.add_credential(&Secret::new(label)));
    }
    let config = LogConfig {
        stderr: Some(format),
        redactor: Some(secrets),
        ..LogConfig::default()
    };
    let output = capture(&config, None, || {
        for label in labels.map(Label) {
            let (span, fields) = verona_log::span!(INFO, "transfer"; initial = label, late: Label);
            fields.late.record(&label);
            span.in_scope(|| {
                verona_log::info!("sent {label} successfully", label;
                    note = label, nested = Some(&label), count = 42_u32);
            });
        }
    });
    assert_eq!(output.lines().count(), labels.len());
    output
}

#[test]
fn checked_human_scrubs_controls_before_and_after_field_quoting() {
    for line in checked_collisions(LogFormat::Human).lines() {
        assert!(line.contains("count=42"), "{line}");
        assert!(
            line.contains(&format!("sent {REDACTED} successfully")),
            "{line}"
        );
        for field in ["initial", "late", "note"] {
            assert!(line.contains(&format!("{field}={REDACTED:?}")), "{line}");
        }
        let nested = format!("Some({REDACTED:?})");
        assert!(line.contains(&format!("nested={nested:?}")), "{line}");
        assert!(!line.contains("probe"), "{line}");
    }
}

#[test]
fn checked_json_scrubs_projected_controls_after_json_decoding() {
    for line in checked_collisions(LogFormat::Json).lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        assert_eq!(event["fields"]["count"], 42);
        assert_eq!(
            event["fields"]["message"],
            format!("sent {REDACTED} successfully")
        );
        assert_eq!(event["fields"]["note"], REDACTED);
        assert_eq!(event["fields"]["nested"], format!("Some({REDACTED:?})"));
        for span in [&event["span"], &event["spans"][0]] {
            assert_eq!(span["initial"], REDACTED);
            assert_eq!(span["late"], REDACTED);
        }
        assert!(!line.contains("probe"), "{line}");
    }
}

#[test]
fn escaped_credentials_are_hidden_in_fields_and_both_span_views() {
    let key = "demo\"q\\tail\nend\u{1}";
    let secrets = Arc::new(SecretList::new());
    assert!(secrets.add_credential(&Secret::new(key)));
    let records = json_sinks(secrets, || {
        let span = tracing::info_span!("work", plain = key, debug = ?key);
        let _guard = span.enter();
        tracing::info!(plain = key, debug = ?key, "sending");
    });
    for record in records {
        assert_eq!(record["fields"]["message"], "sending");
        for fields in [&record["fields"], &record["span"], &record["spans"][0]] {
            assert_eq!(fields["plain"], REDACTED);
            assert_eq!(fields["debug"], format!("{REDACTED:?}"));
        }
    }
}

#[test]
fn short_credentials_cannot_rewrite_json_syntax_keys_counts_or_unrelated_escapes() {
    for key in ["\"", "\\", "\\n", "1", "42", "true", "count", "a!"] {
        let secrets = Arc::new(SecretList::new());
        assert!(secrets.add_credential(&Secret::new(key)));
        // A literal quote needs a backslash only in its encoded representation.
        let note = if key == "\\" { "A\"B" } else { "A\nB\u{1}C" };
        let records = json_sinks(secrets, || {
            tracing::info!(token = key, count = 42_u64, ok = true, note, "ready");
        });
        for record in records {
            assert_eq!(
                record["fields"],
                json!({"message":"ready", "token":REDACTED, "count":42, "ok":true, "note":note})
            );
        }
    }
}

#[derive(Debug)]
struct ReplaceLine {
    output: &'static str,
    calls: AtomicUsize,
}

impl Redact for ReplaceLine {
    fn redact<'a>(&self, line: &'a str) -> Cow<'a, str> {
        assert!(line.contains("original") && line.contains("detail"));
        self.calls.fetch_add(1, Ordering::Relaxed);
        Cow::Borrowed(self.output)
    }
}

fn emit_original() {
    tracing::info!(detail = "private", "original");
}

#[test]
fn json_hooks_see_one_complete_record_per_sink_and_invalid_replacements_fail_closed() {
    let valid = [
        "{\"fields\":{\"message\":\"changed\"}}\n",
        "{\"fields\":{\"message\":\"changed\"}}",
        "{\"fields\":{\"message\":\"changed\"}}\r\n",
    ];
    for output in valid.into_iter().chain([
        "not JSON\n",
        "{}\n{}\n",
        "{\n\"extra\":true\n}\n",
        "null",
        "[]",
        r#"{"x":"\ud800"}"#,
    ]) {
        let hook = Arc::new(ReplaceLine {
            output,
            calls: AtomicUsize::new(0),
        });
        let records = json_sinks(Arc::<ReplaceLine>::clone(&hook), emit_original);
        assert_eq!(hook.calls.load(Ordering::Relaxed), 2);
        let message = if valid.contains(&output) {
            "changed"
        } else {
            REDACTED
        };
        for record in records {
            assert_eq!(record["fields"]["message"], message);
            assert!(!record.to_string().contains("private"));
        }
    }
}

#[test]
fn only_payload_text_changes_even_with_duplicate_keys_and_exact_numeric_lexemes() {
    let secrets = SecretList::new();
    for key in ["q!", "1", "INFO"] {
        assert!(secrets.add_credential(&Secret::new(key)));
    }
    let original = concat!(
        r#"{"timestamp":"12:01","level":"INFO","target":"q!","fields":{"#,
        r#""q!":"a{]}\"日","timestamp":"q!","level":"INFO","name":"\u0071!","#,
        r#""name":"q!","n":18446744073709551617,"f":1.2300e+1},"spans":[{"level":"q!"}]}"#,
        "\n"
    );
    let expected = concat!(
        r#"{"timestamp":"12:01","level":"INFO","target":"[REDACTED]","fields":{"#,
        r#""q!":"a{]}\"日","timestamp":"[REDACTED]","level":"[REDACTED]","name":"[REDACTED]","#,
        r#""name":"[REDACTED]","n":18446744073709551617,"f":1.2300e+1},"spans":[{"level":"[REDACTED]"}]}"#,
        "\n"
    );
    assert_eq!(
        super::json::checked(secrets.redact_json(original), original),
        expected
    );
    let clean = r#"{"fields":{"count":1,"note":"untouched\n"}}"#;
    assert!(matches!(secrets.redact_json(clean), Cow::Borrowed(line) if line == clean));
}

#[test]
fn nested_text_uses_the_same_scrubber_after_decoding() {
    let secrets = SecretList::new();
    assert!(secrets.add_credential(&Secret::new("q!")));
    for character in ('\0'..='~').chain(['é', '日', '𐀀', '\u{2028}']) {
        let text = format!("{character}q!{character}");
        let entry = json!({"fields": {&text: [text, {"level": text}]}, "level": "INFO"});
        let encoded = entry.to_string();
        let output = secrets.redact_json(&encoded);
        let parsed: Value = serde_json::from_str(&output).unwrap();
        let expected = secrets.redact(&text);
        assert_eq!(
            parsed,
            json!({"fields": {&text: [expected, {"level": expected}]}, "level": "INFO"})
        );
    }
}

#[test]
fn human_hooks_can_still_replace_the_whole_line_with_plain_text() {
    let hook = Arc::new(ReplaceLine {
        output: "plain text\n",
        calls: AtomicUsize::new(0),
    });
    let config = LogConfig {
        redactor: Some(Arc::<ReplaceLine>::clone(&hook)),
        ..LogConfig::default()
    };
    assert_eq!(capture(&config, None, emit_original), hook.output);
    assert_eq!(hook.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn checked_fields_survive_human_and_json_formatting_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let secrets = Arc::new(SecretList::new());
    // Only this short, synthetic collision is registered. The facade alone
    // must protect the private and sensitive fields.
    assert!(secrets.add_credential(&Secret::new("x!")));
    let config = LogConfig {
        filter: Some(format!(
            "info,{}=trace,[upload]=trace",
            verona_types::CONTENT_TARGET
        )),
        file: Some(FileSink::json(&path)),
        redactor: Some(secrets),
        ..LogConfig::default()
    };
    let human = capture(&config, None, || {
        let (work, late) = vl::span!(INFO, "upload";
            attempt = 7_u32, user = "private-initial",
            billed_tokens: BilledTokens, detail: sensitive!(str), missing: u32,
            summary: ContentSummary<'static>,
        );
        let count = BilledTokens::new(42);
        late.billed_tokens.record(&count);
        late.detail.record("sensitive-late");
        late.summary
            .record(&ContentSummary::new("private-result日\né\nx!"));
        work.in_scope(|| {
            vl::log!(INFO, "no bridge in a scoped dispatcher");
            vl::trace!("sent {count:04} ({count}) {label}", count,
                label = public!("速\n\"ok\"\\x!", "Fixed test label");
                complete = true, owner = "private-event",
            );
        });
    });
    let file = std::fs::read_to_string(path).unwrap();
    for text in [&human, &file] {
        assert_eq!(text.lines().count(), 1, "{text}");
        for sentinel in [
            "private-initial",
            "sensitive-late",
            "private-event",
            "private-result",
            "x!",
            "missing",
        ] {
            assert!(!text.contains(sentinel), "{text}");
        }
    }
    let message = format!(r#"sent 0042 (42) 速\n"ok"\{REDACTED}"#);
    assert!(human.contains(&message), "{human}");
    assert!(human.contains("billed_tokens=42"), "{human}");
    assert!(human.contains("summary=\"<23 bytes, 3 lines>\""), "{human}");
    assert!(human.contains("complete=true"), "{human}");
    for field in ["user", "detail", "owner"] {
        assert!(human.contains(&format!("{field}={REDACTED:?}")), "{human}");
    }
    let event: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(
        event["fields"],
        json!({
            "message": message, "complete": true, "owner": REDACTED,
        })
    );
    let span = json!({
        "name": "upload", "attempt": 7, "user": REDACTED, "detail": REDACTED, "billed_tokens": 42,
        "summary": "<23 bytes, 3 lines>",
    });
    assert_eq!(event["span"], span);
    assert_eq!(event["spans"], json!([span]));
}
