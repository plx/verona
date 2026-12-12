//! Explicit loopback discovery and deployment profiles for local servers (#197).
//!
//! Discovery reads metadata only. It never loads weights, sends a chat
//! request, follows a redirect, or persists a server's model list.

use std::{collections::BTreeMap, net::IpAddr, str::FromStr, time::Duration};

use futures::StreamExt;
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};

use super::{ChatClient, ClientError};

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
    Endpoint,
    /// The server could not be reached or rejected the metadata request.
    #[error("local model discovery failed while requesting metadata")]
    Request,
    /// A response exceeded the one MiB metadata limit.
    #[error("local model metadata exceeds 1 MiB")]
    TooLarge,
    /// A list, identity, or context length was malformed.
    #[error("invalid or ambiguous local model metadata")]
    Invalid,
}

fn root(base: &str) -> Result<Url, DiscoveryError> {
    let mut url = Url::parse(base).map_err(|_| DiscoveryError::Endpoint)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "/v1" | "/v1/")
    {
        return Err(DiscoveryError::Endpoint);
    }
    if url.host_str() == Some("localhost") {
        url.set_ip_host(IpAddr::from([127, 0, 0, 1]))
            .map_err(|()| DiscoveryError::Endpoint)?;
    }
    if !url
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback())
    {
        return Err(DiscoveryError::Endpoint);
    }
    Ok(url)
}

fn transport() -> Result<HttpClient, ClientError> {
    HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .map_err(ClientError::Http)
}

async fn read(http: &HttpClient, root: &Url, path: &str) -> Result<Value, DiscoveryError> {
    let endpoint = root.join(path).map_err(|_| DiscoveryError::Endpoint)?;
    let request = http
        .request(Method::GET, endpoint)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| DiscoveryError::Request)?;
    let mut stream = http
        .execute(request)
        .await
        .map_err(|_| DiscoveryError::Request)?
        .into_byte_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| DiscoveryError::Request)?;
        if bytes.len().saturating_add(chunk.len()) > 1024 * 1024 {
            return Err(DiscoveryError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| DiscoveryError::Invalid)
}

impl LocalServer {
    /// Build a profiled Chat Completions client. Only loopback endpoints
    /// are accepted and system proxies and redirects are disabled.
    ///
    /// # Errors
    /// Returns a client error for invalid provider names, URLs or transports.
    pub fn client(self, provider: &str, base_url: &str) -> Result<ChatClient, ClientError> {
        let url = root(base_url).map_err(|_| ClientError::Endpoint)?;
        let mut client = ChatClient::with_http(provider, url.as_str(), transport()?)?;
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
    pub async fn discover(self, base_url: &str) -> Result<Vec<LocalModel>, DiscoveryError> {
        let url = root(base_url)?;
        let http = transport().map_err(|_| DiscoveryError::Request)?;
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
