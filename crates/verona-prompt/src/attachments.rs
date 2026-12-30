//! Resolve explicit user attachments to frozen canonical content and provenance (#169).
//!
//! Local paths use the caller's confined execution environment. URLs are
//! fetched at attachment time. Replaying the serialized [`Attachment`] reads
//! neither its original path nor its URL. Inputs, bytes sent to the model,
//! and any truncation are recorded separately.
//!
//! ```no_run
//! use verona_exec::local::LocalEnvironment;
//! use verona_prompt::attachments::{AttachmentLimits, AttachmentResolver, Mention};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let environment = LocalEnvironment::new(".")?;
//! let resolver = AttachmentResolver::new(&environment, AttachmentLimits::default())?;
//! let selection: Mention = "@src/main.rs#L2-L7".parse()?;
//! let attachment = resolver.resolve(&selection).await?;
//! let receipt = serde_json::to_vec(&attachment)?;
//! # Ok(())
//! # }
//! ```

use crate::{
    registry::TemplateRegistry,
    template::{TemplateError, TemplateRef},
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, str::FromStr, time::Duration};
use verona_content::block::ContentBlock;
use verona_exec::env::{EnvError, Environment, FileKind};
use verona_provider::http::{HttpClient, HttpConfig, HttpError};
use verona_types::{
    Blake3Digest, ByteSize, LineNumber, LineRange, ReversedLineRange, ZeroLineNumber,
};

mod content;

/// An explicitly selected input. A filesystem path can resolve to text, an
/// image, a PDF or a directory listing. Selections use inclusive, one-based lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mention {
    /// A file or a directory within the execution environment.
    Path {
        /// The path as entered by the user.
        path: PathBuf,
    },
    /// Selected lines of a text file.
    ///
    /// It serializes as one object with `path`, `start` and `end`, the form
    /// frozen [`Attachment`] objects hold, and deserializing checks the
    /// range as the parser does.
    Selection {
        /// The file as entered by the user.
        path: PathBuf,
        /// The lines to include, both ends included.
        #[serde(flatten)]
        lines: LineRange,
    },
    /// An explicit HTTP or HTTPS URL.
    Url {
        /// The URL as entered by the user.
        url: String,
    },
}

impl FromStr for Mention {
    type Err = AttachmentError;
    /// Parse a literal path, HTTP(S) URL, or `file#L2-L7`/`file#L2` selection.
    /// A leading `@` is accepted for mention syntax. Use `./@name` for a
    /// filename starting with a literal `@`.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.strip_prefix('@').unwrap_or(input);
        if input.is_empty() {
            return Err(AttachmentError::Empty);
        }
        if input.contains("://") {
            checked_url(input)?;
            return Ok(Self::Url { url: input.into() });
        }
        if let Some((file, range)) = input.rsplit_once("#L")
            && range.starts_with(|c: char| c.is_ascii_digit())
        {
            if file.is_empty() {
                return Err(AttachmentError::Range);
            }
            return Ok(Self::Selection {
                path: file.into(),
                lines: line_range(range)?,
            });
        }
        Ok(Self::Path { path: input.into() })
    }
}

/// Parses the `2-L7` or `2` that follows `#L` in a selection.
fn line_range(range: &str) -> Result<LineRange, AttachmentError> {
    let (start, end) = range.split_once("-L").unwrap_or((range, range));
    #[expect(
        clippy::map_err_ignore,
        reason = "Range names no cause: text that is not a number, line 0 and a reversed range are all the same mistake to the user"
    )]
    let line = |text: &str| {
        let number = text.parse().map_err(|_| AttachmentError::Range)?;
        LineNumber::new(number).map_err(|ZeroLineNumber| AttachmentError::Range)
    };
    LineRange::new(line(start)?, line(end)?)
        .map_err(|ReversedLineRange { .. }| AttachmentError::Range)
}

/// Where an attachment was resolved. This accompanies the exact included content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Origin {
    /// The path in its execution environment.
    Workspace {
        /// Stable environment id.
        environment: String,
        /// Absolute resolved path.
        path: PathBuf,
    },
    /// The final URL after redirects.
    Remote {
        /// Effective HTTP(S) URL.
        url: String,
    },
}

/// Journal-ready receipt. The first block identifies the source and any
/// truncation; following blocks hold the selected text or native media.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// The user's original selection.
    pub mention: Mention,
    /// The resolved source.
    pub origin: Origin,
    /// BLAKE3 of the complete source bytes, before decoding or selection.
    /// The receipt stores bare lowercase hex, or null for a clipped source
    /// or a directory listing.
    pub source_digest: Option<Blake3Digest>,
    /// Some source content was omitted due to a limit.
    pub truncated: bool,
    /// The template used to identify the attachment.
    pub template: TemplateRef,
    /// Template dependencies used to render the source line.
    pub dependencies: Vec<TemplateRef>,
    /// The exact blocks to include in the message.
    pub blocks: Vec<ContentBlock>,
}

/// Per-attachment limits. Long text is shortened on a UTF-8 boundary and an
/// oversized media body is omitted whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentLimits {
    /// Maximum source bytes to materialize. Defaults to 5 MiB.
    pub source_bytes: ByteSize,
    /// Maximum bytes of model-facing text per attachment, excluding its label. Defaults to 100 KiB.
    pub text_bytes: ByteSize,
    /// Maximum names in a directory listing. Defaults to 256.
    pub directory_entries: usize,
}

impl Default for AttachmentLimits {
    fn default() -> Self {
        Self {
            source_bytes: ByteSize::from_mib(5),
            text_bytes: ByteSize::from_kib(100),
            directory_entries: 256,
        }
    }
}

/// Failure to resolve an explicit user input.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    /// The reference was empty.
    #[error("empty attachment mention")]
    Empty,
    /// A line range was malformed or outside the complete file.
    #[error("attachment selection requires an existing, inclusive one-based line range")]
    Range,
    /// The reference did not identify a regular file or a directory, or a path was not UTF-8.
    #[error("unsupported attachment path: {0}")]
    Path(PathBuf),
    /// Only HTTP(S) addresses without embedded credentials are accepted.
    #[error("attachment requires an HTTP(S) URL without embedded credentials")]
    Url,
    /// The environment denied the path or could not read it.
    #[error(transparent)]
    Environment(#[from] EnvError),
    /// The HTTP client could not be built.
    #[error(transparent)]
    Client(#[from] HttpError),
    /// The HTTP fetch failed.
    #[error("fetching attachment")]
    Http(#[from] reqwest::Error),
    /// The file cannot be represented as text or supported media.
    #[error("unsupported binary attachment: {0}")]
    Binary(String),
    /// A source label could not be rendered.
    #[error(transparent)]
    Template(#[from] TemplateError),
}

/// Turns a byte budget for a directory listing into the most entries it can
/// show, so that no more are read than the listing could hold.
///
/// `content::directory` writes each entry on a line of its own: the name as
/// a JSON string, a kind marker and a newline. The shortest line, a
/// one-character name with no marker, takes four bytes (`"a"` and `\n`), so
/// a listing of `text_bytes` shows at most `text_bytes / 4` entries.
fn entries_within(text_bytes: ByteSize) -> usize {
    text_bytes.to_usize().unwrap_or(usize::MAX) / 4
}

#[expect(
    clippy::map_err_ignore,
    reason = "Url says the whole rule for what the user typed"
)]
fn checked_url(raw: &str) -> Result<Url, AttachmentError> {
    let url = Url::parse(raw).map_err(|_| AttachmentError::Url)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(AttachmentError::Url);
    }
    Ok(url)
}

/// The most time a URL attachment may take, from connecting until its body
/// has been read, redirects included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// A resolver for explicit user inputs. It carries no provider credentials.
#[derive(Debug)]
pub struct AttachmentResolver<'a> {
    environment: &'a dyn Environment,
    http: HttpClient,
    limits: AttachmentLimits,
    templates: TemplateRegistry,
}

impl<'a> AttachmentResolver<'a> {
    /// Build a resolver with bounded HTTP reads and the embedded source template.
    ///
    /// URL fetches use Verona's HTTP client policy, including its connect
    /// timeout and user agent, and may take 30 seconds in all. Each redirect
    /// must lead to another HTTP(S) URL without credentials, at most ten times.
    ///
    /// # Errors
    ///
    /// Returns a client setup or template error.
    pub fn new(
        environment: &'a dyn Environment,
        limits: AttachmentLimits,
    ) -> Result<Self, AttachmentError> {
        let redirects = reqwest::redirect::Policy::custom(|hop| {
            if checked_url(hop.url().as_str()).is_err() {
                return hop.error("unsupported attachment redirect");
            }
            if hop.previous().len() >= 10 {
                return hop.error("too many attachment redirects");
            }
            hop.follow()
        });
        let http = HttpClient::with_redirect_policy(HttpConfig::default(), redirects)?;
        let templates = TemplateRegistry::from_embedded([(
            "attachments/source.md",
            include_str!("../templates/attachments/source.md"),
        )])?;
        Ok(Self {
            environment,
            http,
            limits,
            templates,
        })
    }

    /// Read and freeze one explicit attachment.
    ///
    /// # Errors
    ///
    /// Returns a typed error for unavailable sources, unsupported content, and invalid selections.
    pub async fn resolve(&self, mention: &Mention) -> Result<Attachment, AttachmentError> {
        let limit = self
            .limits
            .source_bytes
            .to_usize()
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let (origin, label, body) = match mention {
            Mention::Path { path } | Mention::Selection { path, .. } => {
                let resolved = self.environment.resolve(path)?;
                let label = resolved
                    .to_str()
                    .ok_or_else(|| AttachmentError::Path(resolved.to_path_buf()))?
                    .to_owned();
                let origin = Origin::Workspace {
                    environment: self.environment.id().as_str().into(),
                    path: resolved.to_path_buf(),
                };
                let meta = self.environment.metadata(&resolved).await?;
                let body = match meta.kind {
                    FileKind::Dir if matches!(mention, Mention::Path { .. }) => content::directory(
                        self.environment
                            .read_dir_prefix(
                                &resolved,
                                self.limits
                                    .directory_entries
                                    .min(entries_within(self.limits.text_bytes)),
                            )
                            .await?,
                        self.limits,
                    )?,
                    FileKind::File => {
                        let bytes = self.environment.read_prefix(&resolved, limit).await?;
                        content::body(bytes, mention, self.limits)?
                    }
                    _ => return Err(AttachmentError::Path(resolved.into_path_buf())),
                };
                (origin, label, body)
            }
            Mention::Url { url } => {
                let mut response = self
                    .fetch(checked_url(url)?)
                    .send()
                    .await?
                    .error_for_status()?;
                let effective = checked_url(response.url().as_str())?.to_string();
                let mut bytes = Vec::new();
                while bytes.len() < limit {
                    let Some(chunk) = response.chunk().await? else {
                        break;
                    };
                    let take = chunk.len().min(limit - bytes.len());
                    bytes.extend_from_slice(&chunk[..take]);
                }
                (
                    Origin::Remote {
                        url: effective.clone(),
                    },
                    effective,
                    content::body(bytes, mention, self.limits)?,
                )
            }
        };
        let label = match mention {
            Mention::Selection { lines, .. } => {
                format!("{label}#L{}-L{}", lines.start(), lines.end())
            }
            _ => label,
        };
        let rendered = self.templates.render(
            "attachments/source.md",
            &minijinja::context!(source=>label,truncated=>body.truncation.as_deref()),
        )?;
        let mut blocks = vec![ContentBlock::text(rendered.text)];
        blocks.extend(body.content);
        Ok(Attachment {
            mention: mention.clone(),
            origin,
            source_digest: body.digest,
            truncated: body.truncation.is_some(),
            template: rendered.template,
            dependencies: rendered.dependencies,
            blocks,
        })
    }

    /// A `GET` for a URL attachment. The body is read straight from reqwest,
    /// outside `HttpClient::execute`, so the config's first-byte and idle
    /// timeouts do not apply: [`FETCH_TIMEOUT`] bounds the whole fetch
    /// instead, as a per-request timeout.
    fn fetch(&self, url: Url) -> reqwest::RequestBuilder {
        self.http.reqwest().get(url).timeout(FETCH_TIMEOUT)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use verona_exec::env::{DirEntry, DirectoryPage};

    use super::*;

    /// A page of one-character names, the shortest lines a listing has.
    fn shortest_names(count: u8) -> DirectoryPage {
        DirectoryPage {
            entries: (b'a'..b'a' + count)
                .map(|letter| {
                    let name = OsString::from(char::from(letter).to_string());
                    DirEntry {
                        path: PathBuf::from(&name),
                        name,
                        kind: FileKind::File,
                    }
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn a_byte_budget_holds_exactly_the_entries_it_allows() {
        let limits = AttachmentLimits {
            text_bytes: ByteSize::new(12),
            ..AttachmentLimits::default()
        };
        assert_eq!(entries_within(limits.text_bytes), 3);
        let fits = content::directory(shortest_names(3), limits).expect("lists");
        assert_eq!(fits.truncation, None);
        let over = content::directory(shortest_names(4), limits).expect("lists");
        assert_eq!(
            over.truncation.as_deref(),
            Some("Showing 3 of the directory's entries.")
        );
    }

    #[test]
    fn url_fetches_have_a_connect_timeout_and_a_total_bound() {
        let environment = verona_exec::local::LocalEnvironment::new(".").unwrap();
        let resolver = AttachmentResolver::new(&environment, AttachmentLimits::default()).unwrap();
        // docs/user-guide.md states both limits for URL attachments.
        assert_eq!(
            resolver.http.config().connect_timeout,
            Duration::from_secs(10)
        );
        let request = resolver
            .fetch(Url::parse("https://example.com/notes").unwrap())
            .build()
            .unwrap();
        assert_eq!(request.timeout(), Some(&Duration::from_secs(30)));
    }
}
