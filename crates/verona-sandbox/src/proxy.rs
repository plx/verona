//! Per-command HTTP over a private Unix socket, forwarded to one HTTPS origin (#239).
//!
//! A port-only allowlist cannot distinguish a localhost proxy from another
//! service on the same port. Leave IP sockets blocked in the worker instead.
//! Never forward credentials, arbitrary headers, tunnels, redirects or bodies
//! from a command. The proxy is dropped together with the running command.

mod destination;
#[cfg(test)]
mod tests;

pub(super) use destination::valid_domain;

use std::{
    convert::Infallible,
    fs, io,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use tokio::net::UnixListener;
use verona_exec::{
    process::Shell,
    shell_tool::{ProxyService, ShellEgress},
};
use verona_model::id::OperationId;

const LIMIT: usize = 1024 * 1024;
const CONNECTIONS: usize = 16;

#[derive(Clone, Debug)]
pub(super) struct Proxy {
    domain: String,
    operation: OperationId,
    used: Arc<AtomicBool>,
    #[cfg(test)]
    fixture: Option<std::net::SocketAddr>,
}

impl Proxy {
    pub(super) fn new(domain: &str, operation: OperationId) -> Self {
        Self {
            domain: domain.to_owned(),
            operation,
            used: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            fixture: None,
        }
    }

    async fn serve(self, listener: UnixListener) {
        // Serial connections bound peak memory. Each consumes one of the
        // command's slots, including malformed or stalled requests.
        let mut remaining = CONNECTIONS;
        while let Ok((socket, _)) = listener.accept().await {
            let exhausted = remaining == 0;
            remaining = remaining.saturating_sub(1);
            let handler = service_fn(|request| async {
                let reply = if exhausted {
                    Err(StatusCode::TOO_MANY_REQUESTS)
                } else {
                    self.forward(request).await
                };
                Ok::<_, Infallible>(reply.unwrap_or_else(refusal))
            });
            let mut http = http1::Builder::new();
            let connection = http
                .keep_alive(false)
                .max_buf_size(8192)
                .max_headers(32)
                .serve_connection(TokioIo::new(socket), handler);
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a failed connection concerns only its client, which sees that itself, and the time limit bounds each one"
            )]
            let _ = tokio::time::timeout(Duration::from_secs(10), connection).await;
        }
    }

    async fn forward(
        &self,
        request: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, StatusCode> {
        let headers = request.headers();
        let mut hosts = headers.get_all(header::HOST).iter();
        let uri = request.uri();
        if !matches!(*request.method(), Method::GET | Method::HEAD)
            || uri.authority().is_some()
            || uri.scheme().is_some()
            || !uri.path().starts_with('/')
            || uri.path().starts_with("//")
            || uri.path().contains('\\')
            || !hosts
                .next()
                .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(self.domain.as_bytes()))
            || hosts.next().is_some()
            || [
                header::CONTENT_LENGTH,
                header::TRANSFER_ENCODING,
                header::UPGRADE,
                header::EXPECT,
            ]
            .iter()
            .any(|name| headers.contains_key(name))
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let (client, url) = self.destination(uri).await?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the sandboxed command gets only a status, and reqwest's error can tell it about the host's network"
        )]
        let mut response = client
            .request(request.method().clone(), url)
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let status = response.status();
        if status.is_redirection() || status.is_informational() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let mut data = Vec::new();
        #[expect(
            clippy::map_err_ignore,
            reason = "the sandboxed command gets only a status, and reqwest's error can tell it about the host's network"
        )]
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
        {
            if chunk.len() > LIMIT - data.len() {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            data.extend_from_slice(&chunk);
        }
        let mut reply = Response::new(Full::new(Bytes::from(data)));
        *reply.status_mut() = status;
        Ok(reply)
    }
}

fn refusal(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(format!("Verona proxy: {status}\n"))));
    *response.status_mut() = status;
    response
}

impl ShellEgress for Proxy {
    fn domain(&self) -> &str {
        &self.domain
    }

    fn open(&self, operation: OperationId, worker: &mut Shell) -> io::Result<ProxyService> {
        if operation != self.operation || self.used.swap(true, Ordering::Relaxed) {
            return Err(io::Error::other(
                "shell proxy approval expired or mismatched",
            ));
        }
        // Keep the pathname short enough for sockaddr_un on both platforms.
        let directory = tempfile::Builder::new()
            .prefix("verona-")
            .rand_bytes(22)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let path = directory.path().canonicalize()?.join("proxy");
        let listener = UnixListener::bind(&path)?;
        worker.args.push("--proxy".into());
        worker.args.push(path.into_os_string());
        let service = self.clone();
        Ok(Box::pin(async move {
            let _directory = directory;
            service.serve(listener).await;
        }))
    }
}
