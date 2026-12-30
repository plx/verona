//! `[visibility]` reaches every file tool of a real session (#869), and its
//! scheduler (#873).

use std::fs;

use super::{Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response};

/// One reply that calls each of `calls`, a tool's name and its input.
fn reply(calls: &[(&str, Value)]) -> String {
    use std::fmt::Write;

    let start = json!({"type":"message_start","message":{"id":"m1","model":"claude-opus-5-5",
        "role":"assistant","content":[],"usage":{"input_tokens":8,"output_tokens":1}}});
    let mut events = vec![start];
    for (index, (name, input)) in calls.iter().enumerate() {
        let block = json!({"type":"tool_use","id":format!("call-{index}"),"name":name,"input":{}});
        let delta = json!({"type":"input_json_delta","partial_json":input.to_string()});
        events.extend([
            json!({"type":"content_block_start","index":index,"content_block":block}),
            json!({"type":"content_block_delta","index":index,"delta":delta}),
            json!({"type":"content_block_stop","index":index}),
        ]);
    }
    let delta = json!({"stop_reason":"tool_use","stop_sequence":null});
    events.extend([
        json!({"type":"message_delta","delta":delta,"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    events.iter().fold(String::new(), |mut stream, event| {
        let name = event["type"].as_str().expect("event type");
        writeln!(stream, "event: {name}\ndata: {event}\n").expect("write String");
        stream
    })
}

/// The project adds an ignore file, and tries to take the default one off the
/// list by leaving it out. The person's settings let the tools do anything
/// else. The scheduler refuses each call that names a hidden path before its
/// tool runs, and what the tools list comes from the same filter.
#[tokio::test]
async fn every_call_and_listing_goes_by_the_filter_that_the_settings_name() {
    let f = Fixture::new();
    let write = |path: &str, text: &str| {
        let path = f.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "home/config/config.toml",
        &format!(
            "permissions.default_mode='bypass'\n[lsp]\ntools=true\n[lsp.servers.fixture]\n\
             command={}\nargs=['{}','--record']\n\
             languages={{fixture=['sym']}}\n",
            json!(verona_testkit::checkout::python()),
            verona_testkit::package_path!("../verona-lsp/tests/symbols.py")
        ),
    );
    write(
        ".verona/config.toml",
        "visibility.ignore_files=['.aiexclude']\n",
    );
    write(".veronaignore", "one/\n");
    write(".aiexclude", "two/\n");
    for dir in ["one", "two", "open"] {
        write(&format!("{dir}/file.sym"), "greet marker\n");
    }

    let mut calls = Vec::new();
    for dir in ["one", "two"] {
        let path = format!("{dir}/file.sym");
        let edit = json!({"old_string":"marker","new_string":"changed"});
        calls.extend([
            ("read", json!({"path":path})),
            ("view_image", json!({"path":path})),
            ("write", json!({"path":path,"content":"changed"})),
            (
                "edit",
                json!({"path":path,"old_string":"marker","new_string":"changed"}),
            ),
            ("multi_edit", json!({"path":path,"edits":[edit]})),
            ("glob", json!({"path":dir,"pattern":"**"})),
            ("list", json!({"path":dir})),
            ("grep", json!({"path":dir,"pattern":"marker"})),
            ("lsp", json!({"path":path,"operation":"document_symbols"})),
        ]);
    }
    let refused = calls.len();
    calls.extend([
        ("glob", json!({"pattern":"**/*.sym"})),
        ("list", json!({"depth":2})),
        ("grep", json!({"pattern":"marker"})),
    ]);

    let server = MockServer::start().await;
    for data in [reply(&calls), response()] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(data, "text/event-stream"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let out = f.run(&server.uri(), "json").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = server.received_requests().await.unwrap();
    let first: Value = requests[0].body_json().unwrap();
    let described = first["tools"].to_string();
    let note = "Paths that a .veronaignore or .aiexclude file excludes cannot be ";
    // `read`, `edit`, `multi_edit`, `write` and `lsp`.
    assert_eq!(described.matches(note).count(), 5, "{described}");

    let second: Value = requests[1].body_json().unwrap();
    let results = second["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    let results = results.as_array().unwrap();
    assert_eq!(results.len(), calls.len());
    for (index, ((tool, input), result)) in calls.iter().zip(results).enumerate() {
        assert_eq!(result["tool_use_id"], format!("call-{index}"));
        let text = result["content"].to_string();
        let expected = if index < refused {
            // The tool's own refusal does not name the tool.
            let denied = format!("Permission denied for {tool}: `");
            assert!(text.contains(&denied), "{tool} {input}: {text}");
            "is excluded by a .veronaignore or .aiexclude file, so the agent may not "
        } else {
            assert!(text.contains("open/file.sym"), "{tool} {input}: {text}");
            assert!(!text.contains("one") && !text.contains("two"), "{text}");
            "[Left out 2 entries that a .veronaignore or .aiexclude file excludes.]"
        };
        assert!(text.contains(expected), "{tool} {input}: {text}");
    }
    for dir in ["one", "two"] {
        let kept = fs::read_to_string(f.root.join(dir).join("file.sym")).unwrap();
        assert_eq!(kept, "greet marker\n");
    }
    assert!(!f.root.join("server-started").exists());
}
