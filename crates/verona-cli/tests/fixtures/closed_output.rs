//! An output of a command that nobody reads (#1479).

use std::{
    io::{self, Write},
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::Stdio,
};

fn socket() -> UnixStream {
    let (writer, _reader) = UnixStream::pair().expect("socket pair");
    writer.shutdown(Shutdown::Write).expect("stop writing");
    writer
}

/// An output on which each write fails as on a pipe that nobody reads. A
/// pipe would work until the last copy of its other end is closed, and a
/// child of another test can inherit one.
pub(super) fn closed() -> Stdio {
    OwnedFd::from(socket()).into()
}

/// The error of a write to [`closed`].
pub(super) fn cause() -> io::Error {
    socket()
        .write_all(b"answer")
        .expect_err("a write to a closed output")
}
