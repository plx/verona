//! Session-local stdio declarations from ACP editors (#296).

use super::{ErrorInfo, ErrorKind, Result, invalid};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use verona_credentials::environment::SecretEnvironment;
use verona_mcp::{Endpoint, Lifecycle, McpSource, config::validate_command_line};
use verona_tools::source::ToolSource;
use verona_types::{EnvVarName, ToolNamespace};

#[derive(Deserialize)]
struct Declaration {
    name: String,
    command: PathBuf,
    args: Option<Vec<String>>,
    env: Option<Vec<Variable>>,
}

#[derive(Deserialize)]
struct Variable {
    name: String,
    value: String,
}

#[derive(PartialEq, Eq)]
struct Stdio {
    command: PathBuf,
    args: Vec<String>,
    env: BTreeMap<EnvVarName, String>,
}

/// Validated ACP stdio servers for one session. Command lines and environment
/// values stay in memory and are excluded from diagnostics.
#[derive(Default, PartialEq, Eq)]
pub struct McpServers(BTreeMap<ToolNamespace, Stdio>);

impl fmt::Debug for McpServers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set()
            .entries(self.names().map(ToolNamespace::as_str))
            .finish()
    }
}

impl McpServers {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn parse(values: Vec<Value>) -> Result<Self> {
        let mut servers = BTreeMap::new();
        for value in values {
            if value.get("type").is_some_and(|kind| kind != "stdio") {
                return Err(invalid("this agent accepts only stdio MCP servers"));
            }
            #[expect(
                clippy::map_err_ignore,
                reason = "serde's error can quote a value of the declaration, such as a secret in `env`, and the reply goes to the editor"
            )]
            let decl: Declaration = serde_json::from_value(value)
                .map_err(|_| invalid("invalid MCP server declaration"))?;
            // Keep the invalid name out of the reply to the editor.
            let Ok(name) = ToolNamespace::new(decl.name) else {
                return Err(invalid("invalid or duplicate MCP server name"));
            };
            if servers.contains_key(&name) {
                return Err(invalid("invalid or duplicate MCP server name"));
            }
            let args = decl.args.unwrap_or_default();
            // One reply covers both rules, so it drops the field that the shared
            // check names. That error holds no value from the declaration.
            if !decl.command.is_absolute() || validate_command_line(&decl.command, &args).is_err() {
                return Err(invalid(
                    "MCP servers require an absolute executable path and valid arguments",
                ));
            }
            let mut env = BTreeMap::new();
            for var in decl.env.unwrap_or_default() {
                // One reply covers every rule, so it drops which one the name
                // breaks.
                let valid = EnvVarName::new(var.name).is_ok_and(|name| {
                    !var.value.contains('\0') && env.insert(name, var.value).is_none()
                });
                if !valid {
                    return Err(invalid("invalid or duplicate MCP environment variable"));
                }
            }
            servers.insert(
                name,
                Stdio {
                    command: decl.command,
                    args,
                    env,
                },
            );
        }
        Ok(Self(servers))
    }

    /// Server namespaces in deterministic registration order.
    pub fn names(&self) -> impl Iterator<Item = &ToolNamespace> {
        self.0.keys()
    }

    /// Start the client's servers after the host has approved the checkout
    /// and checked for conflicts with its own configuration.
    ///
    /// # Errors
    /// Returns a sanitized error if any handshake or process launch fails.
    pub async fn connect(
        &self,
        cwd: &Path,
        secrets: &SecretEnvironment,
        timeout: Duration,
    ) -> std::result::Result<BTreeMap<ToolNamespace, Arc<dyn ToolSource>>, ErrorInfo> {
        let mut sources: BTreeMap<ToolNamespace, Arc<dyn ToolSource>> = BTreeMap::new();
        for (name, server) in &self.0 {
            let endpoint = Endpoint::Stdio {
                program: server.command.clone(),
                args: server.args.iter().map(Into::into).collect(),
                cwd: cwd.to_owned(),
                secrets: secrets.clone(),
            };
            #[expect(
                clippy::map_err_ignore,
                reason = "the error can hold text of the server, which can repeat a value of `env`, and the reply goes to the editor"
            )]
            let source =
                McpSource::with_environment(endpoint, Lifecycle::Auto, timeout, server.env.clone())
                    .await
                    .map_err(|_| {
                        ErrorInfo::new(
                            ErrorKind::InvalidCommand,
                            format!("could not start client MCP server {name}"),
                        )
                    })?;
            sources.insert(name.clone(), Arc::new(source));
        }
        Ok(sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    proptest! {
        #[test]
        fn invalid_variables_never_enter_the_child_environment(name in ".*[=\u{0}].*") {
            let value = json!({"name":"server","command":"/bin/fixture","env":[{"name":name,"value":"secret"}]});
            prop_assert!(McpServers::parse(vec![value]).is_err());
        }
    }

    #[test]
    fn a_nul_in_a_command_line_is_refused_without_quoting_it() {
        for (command, arg) in [("/bin/SENTINEL\0", "serve"), ("/bin/fixture", "SENTINEL\0")] {
            let value = json!({"name":"server","command":command,"args":["--stdio",arg]});
            let err = McpServers::parse(vec![value]).unwrap_err();
            assert_eq!(
                serde_json::to_value(err).unwrap(),
                json!({"code":-32602,"message":"MCP servers require an absolute executable path and valid arguments"})
            );
        }
    }

    #[test]
    fn each_invalid_variable_gets_one_reply_without_its_name_or_value() {
        let good = json!({"name":"SENTINEL","value":"SENTINEL"});
        for variables in [
            json!([{"name":"","value":"SENTINEL"}]),
            json!([{"name":"SENTINEL=x","value":"SENTINEL"}]),
            json!([{"name":"SENTINEL\0","value":"SENTINEL"}]),
            json!([{"name":"SENTINEL","value":"SENTINEL\0"}]),
            json!([good, good]),
        ] {
            let value = json!({"name":"server","command":"/bin/fixture","env":variables});
            let err = McpServers::parse(vec![value]).unwrap_err();
            assert_eq!(
                serde_json::to_value(err).unwrap(),
                json!({"code":-32602,"message":"invalid or duplicate MCP environment variable"})
            );
        }
        let value = json!({"name":"server","command":"/bin/fixture","env":[good]});
        assert!(McpServers::parse(vec![value]).is_ok());
    }

    #[test]
    fn declarations_omit_sensitive_values_and_reject_ambiguous_transports() {
        let mut server = json!({"name":"server","command":"/bin/fixture","args":["sensitive"],"env":[{"name":"A","value":"secret"}]});
        let servers = McpServers::parse(vec![server.clone()]).ok().unwrap();
        assert_eq!(format!("{servers:?}"), r#"{"server"}"#);
        assert!(McpServers::parse(vec![server.clone(), server.clone()]).is_err());
        server["type"] = json!("stdio");
        assert!(McpServers::parse(vec![server.clone()]).is_ok());
        server["env"] = json!([{"name":"A","value":"one"},{"name":"A","value":"two"}]);
        assert!(McpServers::parse(vec![server.clone()]).is_err());
        server["env"] = Value::Null;
        for transport in [json!("http"), json!("sse"), Value::Null] {
            server["type"] = transport;
            assert!(McpServers::parse(vec![server.clone()]).is_err());
        }
    }
}
