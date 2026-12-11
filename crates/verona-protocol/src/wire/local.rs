//! Same-user local socket listener for Unix hosts (#286).

use interprocess::local_socket::{
    GenericFilePath, ListenerOptions,
    tokio::{Listener, Stream, prelude::*},
};
use std::{io, path::Path};

/// A local socket serving only peers with the server's effective user ID.
/// Dropping the listener removes its socket name. Existing paths are preserved.
#[derive(Debug)]
pub struct LocalListener(Listener);

impl LocalListener {
    /// Binds a filesystem socket. The caller supplies its parent directory.
    ///
    /// # Errors
    ///
    /// Returns the OS error for a busy or invalid path or a failed bind.
    pub fn bind(path: &Path) -> io::Result<Self> {
        let options = ListenerOptions::new().name(path.to_fs_name::<GenericFilePath>()?);
        #[cfg(target_os = "linux")]
        let options = {
            use interprocess::os::unix::local_socket::ListenerOptionsExt;
            options.mode(0o600)
        };
        Ok(Self(options.create_tokio()?))
    }

    /// Accepts a local client after checking kernel-supplied peer credentials.
    /// Other users' connections are dropped before any bytes are processed.
    ///
    /// # Errors
    ///
    /// Returns an error when the listener or peer credential lookup fails.
    pub async fn accept(&self) -> io::Result<Stream> {
        let owner = rustix::process::geteuid().as_raw();
        loop {
            let stream = self.0.accept().await?;
            if stream.peer_creds()?.euid() == Some(owner) {
                return Ok(stream);
            }
        }
    }
}
