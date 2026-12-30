//! Explicit loopback discovery and deployment profiles for local servers (#197).
//!
//! Discovery reads metadata only. It never loads weights, sends a chat
//! request, follows a redirect, or persists a server's model list.

use std::{collections::BTreeMap, str::FromStr, time::Duration};

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use verona_provider::http::{
    BodyError, HttpClient, HttpConfig, HttpError, ProxyConfig, is_refused,
};
use verona_types::{
    ByteSize, HttpEndpoint, InvalidEndpoint,
    endpoint::{ApiRoot, IntoEndpoint, LocalApiRoot},
};

use super::{ChatClient, ClientError};

/// The most bytes of one metadata response that discovery reads.
const MAX_METADATA_BYTES: usize = 1024 * 1024;

/// The dialect spoken by an explicitly configured local deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalServer {
    /// Ollama's OpenAI endpoint and running-model registry.
    Ollama,
    /// llama.cpp's `llama-server`.
    LlamaCpp,
    /// LM Studio's local server.
    LmStudio,
    /// vLLM's OpenAI-compatible server.
    Vllm,
}

impl FromStr for LocalServer {
    type Err = DiscoveryError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        #[expect(
            clippy::map_err_ignore,
            reason = "Profile lists the profiles, as serde's error does"
        )]
        serde_json::from_value(Value::String(value.into())).map_err(|_| DiscoveryError::Profile)
    }
}

/// An advertised identifier and the *serving* window, when reported.
/// A training window alone cannot establish how much context is allocated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocalModel {
    /// Identifier to send unchanged to this deployment.
    pub id: String,
    /// Input and output tokens combined. Unknown for some idle models.
    pub context_window: Option<u64>,
    /// Suggested output reservation for Verona's context pressure calculation.
    pub suggested_output_limit: Option<u64>,
}

/// Reserve a quarter of the serving window, up to 4096 tokens, as a
/// starting point. This is a host hint, not a claim about model capabilities.
/// A usable budget must have room for both input and output.
#[must_use]
pub fn suggested_output_limit(window: u64) -> Option<u64> {
    (window >= 2).then(|| (window / 4).clamp(1, 4096))
}

/// Errors omit server-supplied diagnostics and endpoint details.
#[derive(Debug, Error)]
pub enum DiscoveryError {
    /// The supplied profile is unknown.
    #[error("expected ollama, llama-cpp, lm-studio or vllm")]
    Profile,
    /// The URL must identify a local OpenAI-compatible API root.
    #[error("supply a loopback HTTP(S) API root ending in /v1")]
    Endpoint(#[from] InvalidEndpoint),
    /// The HTTP client could not be built.
    #[error("cannot initialize the HTTP client for local model discovery")]
    Http(#[source] HttpError),
    /// The server could not be reached or rejected the metadata request. This
    /// holds why, without the URL or the text of the server.
    #[error("local model discovery failed while requesting metadata: {0}")]
    Request(String),
    /// A response exceeded the one MiB metadata limit.
    #[error(
        "local model metadata exceeds {}",
        ByteSize::from_len(MAX_METADATA_BYTES)
    )]
    TooLarge,
    /// A list, identity, or context length was malformed.
    #[error("invalid or ambiguous local model metadata")]
    Invalid,
}

fn root(base: impl IntoEndpoint<LocalApiRoot>) -> Result<HttpEndpoint<ApiRoot>, InvalidEndpoint> {
    base.into_endpoint()?.try_into()
}

/// Why a metadata request failed. The texts of [`HttpError`] and its cause can
/// quote the URL and the server's answer.
fn failed(error: &HttpError) -> DiscoveryError {
    const TOO_LATE: &str = "the server did not answer in time";
    let why = match error {
        HttpError::Status(response) => {
            return DiscoveryError::Request(format!("HTTP {}", response.status));
        }
        HttpError::FirstByteTimeout { .. } | HttpError::IdleTimeout { .. } => TOO_LATE,
        HttpError::Connect(cause) | HttpError::Transport { source: cause, .. }
            if cause.is_timeout() =>
        {
            TOO_LATE
        }
        HttpError::Connect(cause) if is_refused(cause) => "connection refused",
        HttpError::Connect(_) => "could not connect",
        HttpError::Transport { .. } => "the connection failed",
        HttpError::Request(_) | HttpError::Config(_) | HttpError::ProxyAddress => {
            "the request could not be built"
        }
        // This client ignores the proxy variables.
        HttpError::Proxy(_) => "a proxy variable cannot be read",
        HttpError::Admission(_) => "a local quota refused the request",
    };
    DiscoveryError::Request(why.to_owned())
}

fn transport() -> Result<HttpClient, HttpError> {
    HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
}

async fn read(
    http: &HttpClient,
    root: &HttpEndpoint<ApiRoot>,
    path: &str,
) -> Result<Value, DiscoveryError> {
    let endpoint = root.as_url().join(path).map_err(InvalidEndpoint::Parse)?;
    let request = http
        .request(Method::GET, endpoint)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| failed(&HttpError::Request(error)))?;
    let bytes = http
        .execute(request)
        .await
        .map_err(|error| failed(&error))?
        .bytes_limited(MAX_METADATA_BYTES)
        .await
        .map_err(|error| match error {
            BodyError::TooLarge { .. } => DiscoveryError::TooLarge,
            BodyError::Read(error) => failed(&error),
        })?;
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote the server's answer"
    )]
    serde_json::from_slice(&bytes).map_err(|_| DiscoveryError::Invalid)
}

impl LocalServer {
    /// Build a profiled Chat Completions client. Only loopback endpoints
    /// are accepted and system proxies and redirects are disabled.
    ///
    /// # Errors
    /// Returns a client error for invalid provider names, URLs or transports.
    pub fn client(
        self,
        provider: impl Into<verona_types::AdapterId>,
        base_url: impl IntoEndpoint<LocalApiRoot>,
    ) -> Result<ChatClient, ClientError> {
        let mut client = ChatClient::with_http(
            provider,
            root(base_url)?,
            transport().map_err(ClientError::Http)?,
        )?;
        client.local = Some(self);
        Ok(client)
    }

    pub(super) const fn version(self) -> &'static str {
        match self {
            Self::Ollama => "chat-ollama-v1",
            Self::LlamaCpp => "chat-llama-cpp-v1",
            Self::LmStudio => "chat-lm-studio-v1",
            Self::Vllm => "chat-vllm-v1",
        }
    }

    /// Read local server metadata at an explicit URL such as
    /// `http://127.0.0.1:11434/v1`. No key or custom headers are sent.
    ///
    /// # Errors
    /// Rejects non-loopback endpoints, failed or oversized responses and
    /// malformed model lists.
    pub async fn discover(
        self,
        base_url: impl IntoEndpoint<LocalApiRoot>,
    ) -> Result<Vec<LocalModel>, DiscoveryError> {
        let url = root(base_url)?;
        let http = transport().map_err(DiscoveryError::Http)?;
        let (path, key) = match self {
            Self::Ollama => ("/api/ps", "models"),
            Self::LmStudio => ("/api/v1/models", "models"),
            Self::LlamaCpp | Self::Vllm => ("/v1/models", "data"),
        };
        let data = read(&http, &url, path).await?;
        let rows = data[key].as_array().ok_or(DiscoveryError::Invalid)?;
        let mut models = BTreeMap::new();
        for row in rows {
            match self {
                Self::Ollama => {
                    if row["remote_host"].is_null() && row["remote_model"].is_null() {
                        add(
                            &mut models,
                            row.get("model").unwrap_or(&row["name"]),
                            &row["context_length"],
                        )?;
                    }
                }
                Self::LmStudio => {
                    if row["type"] == "llm" {
                        let instances = row["loaded_instances"]
                            .as_array()
                            .ok_or(DiscoveryError::Invalid)?;
                        if instances.is_empty() {
                            add(&mut models, &row["key"], &Value::Null)?;
                        }
                        for instance in instances {
                            add(
                                &mut models,
                                &instance["id"],
                                &instance["config"]["context_length"],
                            )?;
                        }
                    }
                }
                Self::LlamaCpp => {
                    // A router can expose several models. Never apply one
                    // process's slot length to unrelated model identifiers.
                    let properties = if rows.len() == 1 {
                        read(&http, &url, "/props").await?
                    } else {
                        Value::Null
                    };
                    add(
                        &mut models,
                        &row["id"],
                        &properties["default_generation_settings"]["n_ctx"],
                    )?;
                }
                Self::Vllm => add(&mut models, &row["id"], &row["max_model_len"])?,
            }
        }
        Ok(models.into_values().collect())
    }
}

fn add(
    models: &mut BTreeMap<String, LocalModel>,
    name: &Value,
    length: &Value,
) -> Result<(), DiscoveryError> {
    let id = name
        .as_str()
        .filter(|s| !s.is_empty() && s.trim() == *s && !s.contains(char::is_control))
        .ok_or(DiscoveryError::Invalid)?
        .to_owned();
    let context_window = if length.is_null() {
        None
    } else {
        Some(
            length
                .as_u64()
                .filter(|v| *v >= 2)
                .ok_or(DiscoveryError::Invalid)?,
        )
    };
    let model = LocalModel {
        id: id.clone(),
        context_window,
        suggested_output_limit: context_window.and_then(suggested_output_limit),
    };
    if models.insert(id, model).is_some() {
        return Err(DiscoveryError::Invalid);
    }
    Ok(())
}
