//! Read an authorized source file for edit diagnostics or a symbol query (#1020).

use std::{io, path::Path};

use tokio::fs::{self, File};
use tokio::io::{AsyncRead, AsyncReadExt};
use verona_types::ByteSize;

pub(crate) const LIMIT: ByteSize = ByteSize::from_mib(2);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Text(String),
    /// Only a missing metadata lookup can mean a file has yet to be created.
    Missing,
    Unsupported,
}

/// Why a source file that may exist could not be read.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// The metadata lookup failed, or the path could not be resolved again
    /// after the read, for a reason other than a missing file.
    #[error("could not inspect the source file")]
    Metadata(#[source] io::Error),
    /// The file could not be opened.
    #[error("could not open the source file")]
    Open(#[source] io::Error),
    /// The file was opened, but reading it failed.
    #[error("could not read the source file")]
    Read(#[source] io::Error),
}

pub(crate) async fn read(path: &Path) -> Result<Source, SourceError> {
    read_with(path, File::open(path)).await
}

async fn read_with<R: AsyncRead + Unpin>(
    path: &Path,
    open: impl Future<Output = io::Result<R>>,
) -> Result<Source, SourceError> {
    let metadata = match fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Source::Missing),
        Err(error) => return Err(SourceError::Metadata(error)),
    };
    if !metadata.is_file() || ByteSize::new(metadata.len()) > LIMIT {
        return Ok(Source::Unsupported);
    }
    // Open only after the metadata check. Read one extra byte to detect
    // growth, and decode separately so a read error keeps its cause.
    let file = open.await.map_err(SourceError::Open)?;
    let mut bytes = Vec::new();
    file.take(LIMIT.get() + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(SourceError::Read)?;
    if ByteSize::from_len(bytes.len()) > LIMIT {
        return Ok(Source::Unsupported);
    }
    Ok(String::from_utf8(bytes).map_or(Source::Unsupported, Source::Text))
}

/// Whether `path` leads to `file`, a canonical path. A path that leads nowhere
/// does not.
pub(crate) fn leads_to(path: &Path, file: &Path) -> Result<bool, SourceError> {
    match path.canonicalize() {
        Ok(real) => Ok(real == file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SourceError::Metadata(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::future::ready;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::*;

    #[tokio::test]
    async fn only_regular_utf8_files_up_to_and_including_the_limit_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        assert_eq!(read(&path).await.unwrap(), Source::Missing);
        assert_eq!(read(dir.path()).await.unwrap(), Source::Unsupported);
        let text = "é".repeat(LIMIT.to_usize().unwrap() / 2);
        fs::write(&path, &text).await.unwrap();
        assert_eq!(read(&path).await.unwrap(), Source::Text(text.clone()));
        fs::write(&path, text + "x").await.unwrap();
        assert_eq!(read(&path).await.unwrap(), Source::Unsupported);
        fs::write(&path, [0xff]).await.unwrap();
        assert_eq!(read(&path).await.unwrap(), Source::Unsupported);
    }

    #[tokio::test]
    async fn growth_after_metadata_reads_only_one_byte_beyond_the_limit() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let grown = vec![b'a'; LIMIT.to_usize().unwrap() + 20];
        let mut reader = grown.as_slice();
        let result = read_with(file.path(), ready(Ok(&mut reader)))
            .await
            .unwrap();
        assert_eq!(result, Source::Unsupported);
        assert_eq!(reader.len(), 19);
    }

    struct Broken;

    impl AsyncRead for Broken {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::InvalidData.into()))
        }
    }

    #[tokio::test]
    async fn metadata_open_and_read_failures_keep_their_causes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        // A path below a regular file fails with an error other than "not found".
        let error = read(&file.path().join("child")).await.unwrap_err();
        assert!(
            matches!(&error, SourceError::Metadata(e) if e.kind() == io::ErrorKind::NotADirectory)
        );
        assert!(error.source().is_some());
        let gone = ready(Err::<Broken, _>(io::ErrorKind::NotFound.into()));
        let error = read_with(file.path(), gone).await.unwrap_err();
        assert!(matches!(&error, SourceError::Open(e) if e.kind() == io::ErrorKind::NotFound));
        assert!(error.source().is_some());
        let error = read_with(file.path(), ready(Ok(Broken))).await.unwrap_err();
        assert!(matches!(&error, SourceError::Read(e) if e.kind() == io::ErrorKind::InvalidData));
        assert!(error.source().is_some());
    }
}
