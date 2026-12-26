//! A small SOCKS proxy on loopback. Owned by #1504.
//!
//! It never connects to the address that a client asks for. It writes the
//! address down and sends each connection to the one server that the test
//! chose. So a test can use a name that does not exist, and see whether the
//! client or the proxy was to look it up.

use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;

/// The host that a client asked the proxy to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    /// A name, which the proxy looks up.
    Name(String),
    /// An address. If the URL has a name, the client looked it up.
    Address(IpAddr),
}

/// What a client asked the proxy for. It has no user name or password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The version of the protocol: 4 or 5.
    pub version: u8,
    /// The host of the server.
    pub host: Host,
    /// The port of the server.
    pub port: u16,
}

/// The user name and the password that a SOCKS5 client must send.
struct Login {
    user: String,
    password: String,
}

/// A proxy for `SOCKS4`, `SOCKS4a` and `SOCKS5`. It ends when it is dropped.
pub struct SocksProxy {
    address: SocketAddr,
    asked: mpsc::UnboundedReceiver<Asked>,
    _accept: AbortOnDropHandle<()>,
}

impl fmt::Debug for SocksProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocksProxy")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl SocksProxy {
    /// Starts a proxy that sends every connection to `server`.
    ///
    /// With a `login`, it refuses a SOCKS5 client that sends another user name
    /// or password, or none. SOCKS4 has no password, so such a client is not
    /// checked.
    ///
    /// # Errors
    ///
    /// If no loopback port can be opened.
    pub async fn start(server: SocketAddr, login: Option<(&str, &str)>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let login = login.map(|(user, password)| {
            Arc::new(Login {
                user: user.to_owned(),
                password: password.to_owned(),
            })
        });
        let (sender, asked) = mpsc::unbounded_channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "SocksProxy holds the handle and aborts the task on drop"
        )]
        let accept = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let (login, sender) = (login.clone(), sender.clone());
                // A client sees for itself that its connection failed.
                connections.spawn(serve(client, server, login, sender));
            }
        });
        Ok(Self {
            address,
            asked,
            _accept: AbortOnDropHandle::new(accept),
        })
    }

    /// The address to put in a proxy variable, without a scheme.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// What clients asked for since the last call, in order. A client whose
    /// login was refused asked for nothing.
    pub fn taken(&mut self) -> Vec<Asked> {
        std::iter::from_fn(|| self.asked.try_recv().ok()).collect()
    }
}

/// Serves one connection until either side ends it.
async fn serve(
    mut client: TcpStream,
    server: SocketAddr,
    login: Option<Arc<Login>>,
    sender: mpsc::UnboundedSender<Asked>,
) -> io::Result<()> {
    let version = client.read_u8().await?;
    let (host, port) = match version {
        4 => version_4(&mut client).await?,
        5 => version_5(&mut client, login.as_deref()).await?,
        _ => return Err(ErrorKind::InvalidData.into()),
    };
    let asked = Asked {
        version,
        host,
        port,
    };
    // Written down first, so that a test which has its answer finds it here.
    sender.send(asked).map_err(io::Error::other)?;
    let mut upstream = TcpStream::connect(server).await?;
    let granted: &[u8] = match version {
        4 => &[0, 90, 0, 0, 0, 0, 0, 0],
        _ => &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
    };
    client.write_all(granted).await?;
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

/// Reads the request of a SOCKS4 client after the version. The address
/// 0.0.0.x stands for the name that follows the user name (`SOCKS4a`).
async fn version_4(client: &mut TcpStream) -> io::Result<(Host, u16)> {
    connect_command(client).await?;
    let port = client.read_u16().await?;
    let address = Ipv4Addr::from_bits(client.read_u32().await?);
    text_to_zero(client).await?;
    let host = match address.octets() {
        [0, 0, 0, last] if last != 0 => Host::Name(text_to_zero(client).await?),
        _ => Host::Address(address.into()),
    };
    Ok((host, port))
}

/// Reads the request of a SOCKS5 client after the version (RFC 1928), and
/// checks its login (RFC 1929).
async fn version_5(client: &mut TcpStream, login: Option<&Login>) -> io::Result<(Host, u16)> {
    let offered = counted(client).await?;
    let method = if login.is_some() { 2 } else { 0 };
    if !offered.contains(&method) {
        client.write_all(&[5, 0xff]).await?;
        return Err(ErrorKind::PermissionDenied.into());
    }
    client.write_all(&[5, method]).await?;
    if let Some(login) = login {
        client.read_u8().await?;
        let (user, password) = (counted(client).await?, counted(client).await?);
        let right = user == login.user.as_bytes() && password == login.password.as_bytes();
        client.write_all(&[1, u8::from(!right)]).await?;
        if !right {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    client.read_u8().await?;
    connect_command(client).await?;
    client.read_u8().await?;
    let host = match client.read_u8().await? {
        1 => Host::Address(Ipv4Addr::from_bits(client.read_u32().await?).into()),
        3 => Host::Name(text(counted(client).await?)?),
        4 => Host::Address(Ipv6Addr::from_bits(client.read_u128().await?).into()),
        _ => return Err(ErrorKind::InvalidData.into()),
    };
    Ok((host, client.read_u16().await?))
}

/// Reads the command, which must be CONNECT.
async fn connect_command(client: &mut TcpStream) -> io::Result<()> {
    match client.read_u8().await? {
        1 => Ok(()),
        _ => Err(ErrorKind::Unsupported.into()),
    }
}

/// Reads a byte with a length, then as many bytes.
async fn counted(client: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; client.read_u8().await?.into()];
    client.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// Reads up to the next zero byte.
async fn text_to_zero(client: &mut TcpStream) -> io::Result<String> {
    let mut bytes = Vec::new();
    loop {
        match client.read_u8().await? {
            0 => return text(bytes),
            byte => bytes.push(byte),
        }
    }
}

#[expect(
    clippy::map_err_ignore,
    reason = "the source holds the bytes, which can be a password"
)]
fn text(bytes: Vec<u8>) -> io::Result<String> {
    String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData.into())
}
