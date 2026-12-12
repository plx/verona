//! One client lifecycle for the three rmcp transports (#648).
//!
//! Keep the SDK's concurrent send futures, sequential receives and close
//! behavior. Dispatch only at the transport boundary so the full service
//! loop and both handshakes are compiled once.

use futures::{
    TryFutureExt,
    future::Either::{Left, Right},
};
use rmcp::{
    RoleClient, ServiceError,
    service::{ClientInitializeError, RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{
        DynamicTransportError, StreamableHttpClientTransport, TokioChildProcess, Transport,
    },
};
use verona_tools::result::ToolError;

use crate::failed;

type Http = StreamableHttpClientTransport<reqwest::Client>;
type Authorized = StreamableHttpClientTransport<crate::authorization::Client>;

pub(super) enum ClientTransport {
    Child(TokioChildProcess),
    Http(Http),
    Authorized(Authorized),
}

impl Transport<RoleClient> for ClientTransport {
    type Error = DynamicTransportError;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        // Let the concrete transport register the request immediately,
        // before returning a future that can outlive this mutable borrow.
        match self {
            Self::Child(child) => Left(send(child, item)),
            Self::Http(http) => Right(Left(send(http, item))),
            Self::Authorized(http) => Right(Right(send(http, item))),
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        match self {
            Self::Child(child) => child.receive().await,
            Self::Http(http) => http.receive().await,
            Self::Authorized(http) => http.receive().await,
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        match self {
            Self::Child(child) => close(child).await,
            Self::Http(http) => close(http).await,
            Self::Authorized(http) => close(http).await,
        }
    }
}

fn send<T: Transport<RoleClient> + 'static>(
    transport: &mut T,
    item: TxJsonRpcMessage<RoleClient>,
) -> impl Future<Output = Result<(), DynamicTransportError>> + Send + 'static {
    transport
        .send(item)
        .map_err(DynamicTransportError::new::<T, RoleClient>)
}

async fn close<T: Transport<RoleClient> + 'static>(
    transport: &mut T,
) -> Result<(), DynamicTransportError> {
    transport
        .close()
        .await
        .map_err(DynamicTransportError::new::<T, RoleClient>)
}

// rmcp wraps a send failure in its own DynamicTransportError. Preserve
// the concrete SDK error (including the source chain) through the service,
// then remove just the extra layer before rendering a Verona diagnostic.
fn concrete(error: DynamicTransportError) -> DynamicTransportError {
    match error.downcast::<ClientTransport, RoleClient>() {
        Ok(inner) | Err(inner) => inner,
    }
}

pub(super) fn startup_failed(error: ClientInitializeError) -> ToolError {
    failed(match error {
        ClientInitializeError::TransportError { error, context } => {
            ClientInitializeError::TransportError {
                error: concrete(error),
                context,
            }
        }
        other => other,
    })
}

pub(crate) fn request_failed(error: ServiceError) -> ToolError {
    failed(match error {
        ServiceError::TransportSend(error) => ServiceError::TransportSend(concrete(error)),
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rmcp::transport::streamable_http_client::StreamableHttpError;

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
}
