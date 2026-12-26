//! End-to-end codec fixtures for a single packaged operation (#1589).

#![cfg(test)]

use std::process::ExitStatus;

use serde_json::{Value, json};
use verona_model::id::{IdGen, OperationId, SequentialIdGen};
use verona_tools::exchange::{DOCUMENT_LIMIT, Exchange, ExchangeError, RequestError, Response};
use verona_tools::validate::{
    NativeJsonError, NativeSchema, SchemaBoundary, SchemaCache, decode_native_json,
};
use verona_types::Blake3Digest;
use verona_types::error::ErrorChain;
use verona_types::resource::{ResourceLabel, ResourceName};

const PRIVATE: &str = "untrusted-user-payload";

struct Fixture {
    call: OperationId,
    mode: ResourceName,
    input: NativeSchema,
    success: NativeSchema,
    manual: Option<ResourceLabel>,
    arguments: Value,
}

impl Fixture {
    fn new() -> Self {
        let cache = SchemaCache::new();
        let contract = |boundary, source: &[u8]| {
            cache
                .native(
                    &"@builtin//join:tool".parse().unwrap(),
                    Blake3Digest::of(b"revision"),
                    boundary,
                    source,
                )
                .unwrap()
        };
        Self {
            call: SequentialIdGen::new().next_id(),
            mode: "default".parse().unwrap(),
            input: contract(
                SchemaBoundary::Arguments,
                br#"{
                "type":"object", "additionalProperties":false, "required":["items"],
                "properties":{
                    "items":{"type":"array","items":{"type":"string"}},
                    "version":{"type":"integer"}, "mode":{"type":"string"},
                    "call":{"type":"string"}, "a/b~":{"type":"string"}
                }
            }"#,
            ),
            success: contract(SchemaBoundary::Success, br#"{"type":["string","null"]}"#),
            manual: Some("@builtin//join:manual".parse().unwrap()),
            arguments: json!({"items":["a","b"],"a/b~":PRIVATE}),
        }
    }

    fn exchange(&self) -> Result<Exchange<'_>, RequestError> {
        Exchange::new(
            self.call,
            &self.mode,
            &self.input,
            &self.success,
            self.manual.as_ref(),
            &self.arguments,
        )
    }

    fn reply(&self, value: &Value) -> Result<Response, ExchangeError> {
        self.exchange()
            .unwrap()
            .finish(ExitStatus::default(), value.to_string().as_bytes())
    }

    fn ok(&self, value: &Value) -> Value {
        json!({"version":1,"call":self.call,"status":"ok","value":value})
    }

    fn domain(&self, error: &Value) -> Value {
        json!({"version":1,"call":self.call,"status":"error","error":error})
    }
}

#[test]
fn multiline_arguments_cannot_replace_the_host_identity_or_mode() {
    let mut fixture = Fixture::new();
    let text = format!("a\r\n'b' \"quoted\"\n🦀 {PRIVATE}");
    fixture.arguments = json!({"items":[text],"call":"other","mode":"other","version":42});
    let exchange = fixture.exchange().unwrap();
    let decoded = decode_native_json(exchange.request(), DOCUMENT_LIMIT).unwrap();
    assert_eq!(
        decoded,
        json!({
            "call":fixture.call,"version":1,"mode":"default","arguments":fixture.arguments
        })
    );
    assert!(!format!("{exchange:?}").contains(PRIVATE));
    let written = format!(" \n{}\r\n\t", fixture.ok(&json!(text)));
    let response = exchange
        .finish(ExitStatus::default(), written.as_bytes())
        .unwrap();
    assert!(!format!("{response:?}").contains(PRIVATE));
    assert!(matches!(response,Response::Success(output) if output==text));
}

#[test]
fn rejection_precedes_launch_and_the_document_limit_includes_the_envelope() {
    let mut fixture = Fixture::new();
    fixture.arguments = json!({"items":PRIVATE});
    let error = fixture.exchange().unwrap_err();
    assert!(matches!(error, RequestError::Arguments(_)));
    assert!(!format!("{error:?} {}", ErrorChain::new(&error)).contains(PRIVATE));

    let limit = DOCUMENT_LIMIT.to_usize().unwrap();
    fixture.arguments = json!({"items":["x".repeat(limit-32)]});
    fixture.input.validate(&fixture.arguments).unwrap();
    assert!(matches!(fixture.exchange(), Err(RequestError::TooLarge)));
    std::mem::swap(&mut fixture.input, &mut fixture.success);
    assert!(matches!(fixture.exchange(), Err(RequestError::Boundary)));
}

#[test]
fn success_requires_the_value_even_when_null_is_valid() {
    let fixture = Fixture::new();
    let mut response = fixture.ok(&Value::Null);
    assert!(matches!(
        fixture.reply(&response),
        Ok(Response::Success(Value::Null))
    ));
    response.as_object_mut().unwrap().remove("value");
    assert!(matches!(
        fixture.reply(&response),
        Err(ExchangeError::Envelope)
    ));
    response["error"] = json!({"code":"bad","message":PRIVATE});
    assert!(matches!(
        fixture.reply(&response),
        Err(ExchangeError::Envelope)
    ));
    let error = fixture
        .reply(&fixture.ok(&json!({PRIVATE:PRIVATE})))
        .unwrap_err();
    assert!(matches!(error, ExchangeError::Output(_)));
    assert!(!format!("{error:?} {}", ErrorChain::new(&error)).contains(PRIVATE));
}

#[test]
fn defined_errors_have_a_bounded_explanation_and_only_bound_references() {
    let mut fixture = Fixture::new();
    let error = json!({"code":"empty","message":PRIVATE,"argument":"/items/0",
                       "manual":"@builtin//join:manual"});
    let response = fixture.reply(&fixture.domain(&error)).unwrap();
    assert!(!format!("{response:?}").contains(PRIVATE));
    let Response::Domain(domain) = response else {
        panic!("expected domain failure")
    };
    assert!(!format!("{domain:?}").contains(PRIVATE));
    assert_eq!(domain.code(), "empty");
    assert_eq!(domain.message(), PRIVATE);
    assert_eq!(domain.argument(), Some("/items/0"));
    assert_eq!(domain.manual(), fixture.manual.as_ref());
    for pointer in ["", "/a~1b~0"] {
        let error = json!({"code":"empty","message":"Check the input","argument":pointer});
        assert!(matches!(
            fixture.reply(&fixture.domain(&error)),
            Ok(Response::Domain(_))
        ));
    }
    for (key, value) in [
        ("code", json!("bad code")),
        ("code", json!("a".repeat(65))),
        ("message", json!("  ")),
        ("message", json!("é".repeat(2049))),
        ("message", json!("text\u{001b}")),
        ("argument", json!("missing")),
        ("argument", json!("/unknown")),
        ("argument", json!("/items/9")),
        ("argument", json!("/a~1b~")),
        ("argument", Value::Null),
        ("manual", json!("./untrusted")),
        ("manual", json!("@builtin//join:other")),
        ("manual", Value::Null),
        ("effect", json!("none")),
    ] {
        let mut invalid = error.clone();
        invalid[key] = value;
        let failure = fixture.reply(&fixture.domain(&invalid)).unwrap_err();
        assert!(matches!(failure, ExchangeError::Domain));
        assert!(!format!("{failure:?} {}", ErrorChain::new(&failure)).contains(PRIVATE));
    }
    fixture.manual = None;
    assert!(matches!(
        fixture.reply(&fixture.domain(&error)),
        Err(ExchangeError::Domain)
    ));
}

#[test]
fn accept_one_complete_document_with_no_preamble_or_extra_fields() {
    let fixture = Fixture::new();
    let ok = fixture.ok(&json!(PRIVATE));
    let encoded = ok.to_string();
    let limit = DOCUMENT_LIMIT.to_usize().unwrap();
    let mut padded = encoded.as_bytes().to_vec();
    padded.resize(limit, b' ');
    let finish = |bytes: &[u8]| {
        fixture
            .exchange()
            .unwrap()
            .finish(ExitStatus::default(), bytes)
    };
    assert!(matches!(finish(&padded), Ok(Response::Success(_))));
    padded.push(b' ');
    assert!(matches!(
        finish(&padded),
        Err(ExchangeError::Document(NativeJsonError::TooLarge))
    ));
    let duplicate = format!(
        r#"{{"version":1,"call":"{}","status":"ok","value":"{PRIVATE}","val\u0075e":null}}"#,
        fixture.call
    );
    let nested = format!(
        r#"{{"version":1,"call":"{}","status":"error","error":{{"code":"a","code":"b","message":"{PRIVATE}"}}}}"#,
        fixture.call
    );
    for bytes in [
        Vec::new(),
        vec![0xff],
        b"{} garbage".to_vec(),
        b"\xef\xbb\xbf{}".to_vec(),
        format!("{PRIVATE}\n{encoded}").into_bytes(),
        format!("{encoded}\n{encoded}").into_bytes(),
        format!("{encoded} {PRIVATE}").into_bytes(),
        encoded.as_bytes()[..encoded.len() - 1].to_vec(),
        duplicate.into_bytes(),
        nested.into_bytes(),
    ] {
        let error = finish(&bytes).unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::Document(NativeJsonError::Invalid)
        ));
        assert!(!format!("{error:?} {}", ErrorChain::new(&error)).contains(PRIVATE));
    }
    for (key, value) in [
        ("call", json!(PRIVATE)),
        ("version", json!("1")),
        ("version", json!(2)),
        ("status", json!("running")),
        ("error", json!({})),
        ("stderr", json!(PRIVATE)),
    ] {
        let mut invalid = ok.clone();
        invalid[key] = value;
        let error = fixture.reply(&invalid).unwrap_err();
        assert!(!format!("{error:?} {}", ErrorChain::new(&error)).contains(PRIVATE));
    }
}

#[cfg(unix)]
#[test]
fn a_crash_or_nonzero_exit_overrides_both_response_tags() {
    use std::os::unix::process::ExitStatusExt;

    let fixture = Fixture::new();
    let domain =
        fixture.domain(&json!({"code":"empty","argument":"/items","message":"Supply an item."}));
    assert!(matches!(fixture.reply(&domain), Ok(Response::Domain(_))));
    for body in [fixture.ok(&json!(PRIVATE)), domain] {
        for exit in [ExitStatus::from_raw(1 << 8), ExitStatus::from_raw(9)] {
            let error = fixture
                .exchange()
                .unwrap()
                .finish(exit, body.to_string().as_bytes())
                .unwrap_err();
            assert!(matches!(error, ExchangeError::Execution));
        }
    }
}
