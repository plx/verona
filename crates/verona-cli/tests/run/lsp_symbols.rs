//! Real CLI symbol queries, host opt-in, and path restrictions (#213).

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response, response_with,
};
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn symbol_tools_obey_host_enablement_and_file_read_rules() {
    for (enabled, denied) in [
        (true, "denied.sym"),
        (true, "source.sym"),
        (false, "denied.sym"),
    ] {
        let f = Fixture::new();
        let config = f.root.join("home/config");
        fs::create_dir_all(&config).unwrap();
        // The server is a shell, because `python` can be an absolute path, and the
        // CLI has to look a bare name up on its own `PATH`.
        let python = json!(verona_testkit::checkout::python());
        let script = verona_testkit::package_path!("../verona-lsp/tests/symbols.py");
        fs::write(config.join("config.toml"),format!(
            "[lsp]\ntools={enabled}\n[lsp.servers.fixture]\ncommand='sh'\nargs=['-c','exec \"$1\" \"$0\" --record','{script}',{python}]\nlanguages={{fixture=['sym']}}\n[[permissions.rules]]\neffect='deny'\ntool={{name='read'}}\nargs=[{{path={{anchor='workspace',glob='{denied}'}}}}]\n"
        )).unwrap();
        fs::write(f.root.join("source.sym"), "🚩 def greet():\ngreet()\n").unwrap();
        fs::write(f.root.join("other.sym"), "\n\ngreet()\n").unwrap();
        fs::write(f.root.join("denied.sym"), "hidden").unwrap();
        let server = MockServer::start().await;
        let count = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let data = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    let args =
                        json!({"operation":"references","symbol":"greet","path":"source.sym"});
                    response_with(
                        &json!({"type":"tool_use","id":"refs","name":"lsp","input":{}}),
                        &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                        "tool_use",
                    )
                } else {
                    response()
                };
                ResponseTemplate::new(200).set_body_raw(data, "text/event-stream")
            })
            .expect(2)
            .mount(&server)
            .await;
        let out = f.run(&server.uri(), "json").await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let requests = server.received_requests().await.unwrap();
        let first: Value = requests[0].body_json().unwrap();
        assert_eq!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "lsp"),
            enabled
        );
        let second: Value = requests[1].body_json().unwrap();
        let history = second["messages"].to_string();
        let allowed = enabled && denied != "source.sym";
        assert_eq!(f.root.join("server-started").exists(), allowed, "{history}");
        if allowed {
            assert!(
                history.contains("Untrusted language-server evidence")
                    && history.contains("other.sym"),
                "{history}"
            );
            assert!(!history.contains("denied.sym"), "{history}");
        } else if enabled {
            assert!(
                history.contains("Permission denied for lsp") && !history.contains("other.sym"),
                "{history}"
            );
        } else {
            // A disabled tool is not a permission decision.
            assert!(
                history.contains("lsp was not run")
                    && !history.contains("Permission denied")
                    && !history.contains("other.sym"),
                "{history}"
            );
        }
    }
}
