//! One client lifecycle for the three rmcp transports (#648).
//!
//! Keep the SDK's concurrent send futures, sequential receives and close
//! behavior. Dispatch only at the transport boundary so the full service
//! loop and both handshakes are compiled once. Catalogue changes are also
//! recorded here, in the order the server sent them (#897).

use std::{any::TypeId, error::Error};

use futures::{
    TryFutureExt,
    future::Either::{Left, Right},
};
use rmcp::{
    RoleClient, ServiceError,
    model::{JsonRpcMessage, JsonRpcNotification, ServerNotification},
    service::{ClientInitializeError, RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{
        DynamicTransportError, StreamableHttpClientTransport, TokioChildProcess, Transport,
        streamable_http_client::StreamableHttpError,
    },
};
use tokio::sync::watch;
use verona_tools::result::ToolError;
use verona_types::error::ErrorChain;

use super::client::{Client, Failure};
use crate::failed;

type Http = StreamableHttpClientTransport<Client<reqwest::Client>>;
type Authorized = StreamableHttpClientTransport<Client<crate::authorization::Client>>;

/// One of the transports in [`Kind`], with the transport whose name its
/// errors show. That name leaves out the wrapper [`Client`].
trait Concrete: Transport<RoleClient> + 'static {
    type Named: Transport<RoleClient>;
}

impl Concrete for TokioChildProcess {
    type Named = Self;
}

impl Concrete for Http {
    type Named = StreamableHttpClientTransport<reqwest::Client>;
}

impl Concrete for Authorized {
    type Named = StreamableHttpClientTransport<crate::authorization::Client>;
}

pub(super) enum Kind {
    /// Boxed because it is several times the size of the others.
    Child(Box<TokioChildProcess>),
    Http(Http),
    Authorized(Authorized),
}

pub(super) struct ClientTransport {
    kind: Kind,
    changes: watch::Sender<()>,
}

impl ClientTransport {
    /// Signal `changes` for each catalogue change notification `kind` reads.
    pub(super) const fn new(kind: Kind, changes: watch::Sender<()>) -> Self {
        Self { kind, changes }
    }
}

impl Transport<RoleClient> for ClientTransport {
    type Error = DynamicTransportError;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        // Let the concrete transport register the request immediately,
        // before returning a future that can outlive this mutable borrow.
        match &mut self.kind {
            Kind::Child(child) => Left(send(child.as_mut(), item)),
            Kind::Http(http) => Right(Left(send(http, item))),
            Kind::Authorized(http) => Right(Right(send(http, item))),
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        let message = match &mut self.kind {
            Kind::Child(child) => child.receive().await,
            Kind::Http(http) => http.receive().await,
            Kind::Authorized(http) => http.receive().await,
        };
        // The service loop completes a call as soon as it reads the result,
        // but passes a notification to another task, which may run later.
        // Record the change while reading it, so any result read after it
        // finds the change already pending.
        if let Some(JsonRpcMessage::Notification(JsonRpcNotification {
            notification: ServerNotification::ToolListChangedNotification(_),
            ..
        })) = &message
        {
            self.changes.send_replace(());
        }
        message
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        match &mut self.kind {
            Kind::Child(child) => close(child.as_mut()).await,
            Kind::Http(http) => close(http).await,
            Kind::Authorized(http) => close(http).await,
        }
    }
}

fn dynamic<T: Concrete>(error: T::Error) -> DynamicTransportError {
    DynamicTransportError::from_parts(T::Named::name(), TypeId::of::<T>(), Box::new(error))
}

fn send<T: Concrete>(
    transport: &mut T,
    item: TxJsonRpcMessage<RoleClient>,
) -> impl Future<Output = Result<(), DynamicTransportError>> + Send + 'static {
    transport.send(item).map_err(dynamic::<T>)
}

async fn close<T: Concrete>(transport: &mut T) -> Result<(), DynamicTransportError> {
    transport.close().await.map_err(dynamic::<T>)
}

// rmcp wraps a send failure in its own DynamicTransportError. Preserve
// the concrete SDK error (including the source chain) through the service,
// then remove just the extra layer before rendering a Verona diagnostic.
fn concrete(error: DynamicTransportError) -> DynamicTransportError {
    match error.downcast::<ClientTransport, RoleClient>() {
        Ok(inner) | Err(inner) => inner,
    }
}

/// Render `error` and then `cause`, what went wrong below the HTTP client.
fn with_cause(cause: Option<String>, error: impl std::fmt::Display) -> String {
    match cause {
        Some(cause) => format!("{error}: {cause}"),
        None => error.to_string(),
    }
}

/// Why the HTTP client could not complete a request, such as a refused
/// connection. The SDK's own text stops above this.
fn request_cause(error: &DynamicTransportError) -> Option<String> {
    let Some(StreamableHttpError::Client(error)) = error.error.downcast_ref::<Failure>() else {
        return None;
    };
    error
        .source()
        .map(|cause| ErrorChain::new(cause).to_string())
}

pub(super) fn startup_failed(error: ClientInitializeError) -> ToolError {
    failed(startup_text(error))
}

fn startup_text(error: ClientInitializeError) -> String {
    let message = error.to_string();
    match error {
        ClientInitializeError::TransportError { error, context } => {
            let error = concrete(error);
            with_cause(
                request_cause(&error),
                ClientInitializeError::TransportError { error, context },
            )
        }
        // The message names neither cause. Discovery failed only because the
        // server refused it, as a 2025-era server does, so the cause is what
        // stopped the handshake after it.
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            format!("{message}: {}", startup_text(*fallback))
        }
        _ => message,
    }
}

pub(crate) fn request_failed(error: ServiceError) -> ToolError {
    match error {
        ServiceError::TransportSend(error) => {
            let error = concrete(error);
            failed(with_cause(
                request_cause(&error),
                ServiceError::TransportSend(error),
            ))
        }
        other => failed(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn check<T: Transport<RoleClient> + 'static>(make: impl Fn() -> T::Error) {
        let original = || DynamicTransportError::new::<T, RoleClient>(make());
        let direct = ClientInitializeError::transport::<T>(make(), "fixture");
        let shared = ClientInitializeError::transport::<ClientTransport>(original(), "fixture");
        assert_eq!(
            startup_failed(shared).to_string(),
            failed(direct).to_string()
        );

        let wrapped = DynamicTransportError::new::<ClientTransport, RoleClient>(original());
        let direct = ServiceError::TransportSend(original());
        let shared = ServiceError::TransportSend(wrapped);
        assert_eq!(
            request_failed(shared).to_string(),
            failed(direct).to_string()
        );
    }

    proptest! {
        #[test]
        fn diagnostics_match_the_concrete_sdk_transports(message in ".{0,80}") {
            check::<TokioChildProcess>(|| std::io::Error::other(message.clone()));
            let http = || StreamableHttpError::UnexpectedServerResponse(message.clone().into());
            check::<Http>(http);
            check::<Authorized>(http);
        }
    }

    struct NoSuchHost;

    impl reqwest::dns::Resolve for NoSuchHost {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(async { Err("no such host".into()) })
        }
    }

    // Each request the SDK sends, to a server that no request reaches.
    async fn failures(http: reqwest::Client, authority: &str) -> [Failure; 3] {
        use rmcp::{
            model::ClientJsonRpcMessage, transport::streamable_http_client::StreamableHttpClient,
        };
        let client = Client::new(http);
        let uri: std::sync::Arc<str> =
            format!("http://{authority}/PATH-SENTINEL?token=QUERY-SENTINEL#FRAGMENT-SENTINEL")
                .into();
        let ping: ClientJsonRpcMessage =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).unwrap();
        let none = std::collections::HashMap::new;
        [
            client
                .post_message(std::sync::Arc::clone(&uri), ping, None, None, none())
                .await
                .expect_err("an unreachable server"),
            client
                .get_stream(std::sync::Arc::clone(&uri), None, None, None, none())
                .await
                .err()
                .expect("an unreachable server"),
            client
                .delete_session(uri, "session".into(), None, none())
                .await
                .expect_err("an unreachable server"),
        ]
    }

    #[tokio::test]
    async fn a_failed_request_names_the_cause_and_only_the_origin() {
        #[expect(
            clippy::disallowed_methods,
            reason = "each client fails in one way without reaching a network"
        )]
        let builder = || reqwest::Client::builder().no_proxy();
        // This listener takes a connection and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent = silent.local_addr().unwrap().to_string();
        let dns = builder().dns_resolver(NoSuchHost).build().unwrap();
        let slow = builder()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .unwrap();
        for (client, authority, cause) in [
            (
                dns,
                "docs.example:8080",
                "dns error: error resolving DNS: no such host",
            ),
            (slow, silent.as_str(), "operation timed out"),
        ] {
            for error in failures(client, authority).await {
                // The SDK logs this text and sometimes the `Debug` form.
                let logged = format!("{error} {error:?}");
                assert!(!logged.contains("SENTINEL"), "{logged}");
                let error = dynamic::<Http>(error);
                let text = request_failed(ServiceError::TransportSend(error)).to_string();
                assert!(text.contains(&format!("(http://{authority}/)")), "{text}");
                assert!(text.ends_with(cause), "{text}");
                assert!(!text.contains("SENTINEL"), "{text}");
            }
        }
    }
}
