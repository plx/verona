//! Vertex publisher and deployment selection (#223, #789).

use std::{fmt, str::FromStr};

use url::Url;
use verona_types::{ModelId, ModelIdParts};

use super::ClientError;

/// A Google Cloud project ID or project number.
///
/// A project ID has 6 to 30 lowercase ASCII letters, digits and hyphens,
/// starts with a letter and does not end with a hyphen. A project number
/// has 1 to 20 ASCII digits. Only these characters can reach the request
/// path, so a project cannot change the origin or the resource.
///
/// This is the Google Cloud project, not Verona's own project identity.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GcpProject(String);

impl GcpProject {
    /// Check a project ID or number.
    ///
    /// # Errors
    /// Returns [`ClientError::Project`] for anything else. The error does
    /// not repeat the input.
    pub fn new(project: impl Into<String>) -> Result<Self, ClientError> {
        let project = project.into();
        let id = (6..=30).contains(&project.len()) && label(&project);
        let number =
            (1..=20).contains(&project.len()) && project.bytes().all(|c| c.is_ascii_digit());
        if id || number {
            Ok(Self(project))
        } else {
            Err(ClientError::Project)
        }
    }

    /// The project ID or number.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GcpProject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for GcpProject {
    type Err = ClientError;

    fn from_str(project: &str) -> Result<Self, Self::Err> {
        Self::new(project)
    }
}

/// A Vertex AI location: `global`, the `us` or `eu` multi-region, or a
/// region such as `us-central1`.
///
/// A location has at most 52 lowercase ASCII letters, digits and hyphens,
/// starts with a letter, does not end with a hyphen, and does not have
/// hyphens in both its third and fourth places, so a regional host name
/// stays one plain DNS label. DNS reserves that third-and-fourth pattern
/// for encoded labels such as `xn--`, which a URL parser decodes or
/// rejects. The location selects the Google host; it does not establish
/// that a model is available there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Location(String);

impl Location {
    /// Check a location name.
    ///
    /// # Errors
    /// Returns [`ClientError::Location`] for anything else. The error does
    /// not repeat the input.
    pub fn new(location: impl Into<String>) -> Result<Self, ClientError> {
        let location = location.into();
        // RFC 5891 reserves labels with "--" in the third and fourth places,
        // and the location starts the regional host's first DNS label.
        if location.len() <= 52 && label(&location) && location.get(2..4) != Some("--") {
            Ok(Self(location))
        } else {
            Err(ClientError::Location)
        }
    }

    /// The location name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Location {
    type Err = ClientError;

    fn from_str(location: &str) -> Result<Self, Self::Err> {
        Self::new(location)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Publisher {
    Claude,
    Gemini,
}

impl Publisher {
    /// The publisher that serves `model`, or `None` for an id that this
    /// adapter does not send: one of another family, with a routing or
    /// platform prefix, with a version other than Claude's `@YYYYMMDD`, or
    /// with a name that is not a plain path segment.
    pub(super) fn for_model(model: &ModelId) -> Option<Self> {
        let id = model.as_str();
        let parts = ModelIdParts::parse(id);
        let publisher = match (parts.routing(), parts.platform()) {
            ("", "") if parts.claude().is_some() => Self::Claude,
            ("", "") if parts.name().starts_with("gemini-") => Self::Gemini,
            // The parser takes lowercase words before a `.` for a platform,
            // so it reads `claude-sonnet.` as the platform of
            // `claude-sonnet.x`. No platform's name starts with a family, so
            // here those words are the start of the model's name.
            ("", platform) if platform.starts_with("claude-") => Self::Claude,
            ("", platform) if platform.starts_with("gemini-") => Self::Gemini,
            _ => return None,
        };
        // The parser accepts any text, and `url` puts the id in the request
        // path, so these checks keep it to one plain path segment. The version
        // is read here because the parser's date can also be a `-YYYYMMDD`.
        let (name, version) = match id.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (id, None),
        };
        let (_, rest) = name.split_once('-')?;
        let plain = rest.starts_with(|c: char| c.is_ascii_alphanumeric())
            && rest
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c));
        let known_version = version.is_none_or(|version| {
            publisher == Self::Claude
                && version.len() == 8
                && version.bytes().all(|c| c.is_ascii_digit())
        });
        (plain && known_version).then_some(publisher)
    }

    pub(super) fn url(self, root: &Url, model: &ModelId) -> Option<Url> {
        let (publisher, method) = match self {
            Self::Claude => ("anthropic", "streamRawPredict"),
            Self::Gemini => ("google", "streamGenerateContent"),
        };
        let mut url = root.clone();
        url.path_segments_mut()
            .ok()?
            .extend([publisher, "models", &format!("{model}:{method}")]);
        if self == Self::Gemini {
            url.set_query(Some("alt=sse"));
        }
        Some(url)
    }
}

fn label(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

// The host configures a project and location, never a URL to which
// Application Default Credentials could be forwarded.
pub(super) fn root(project: &GcpProject, location: &Location) -> Result<Url, ClientError> {
    let host = match location.as_str() {
        "global" => "aiplatform.googleapis.com".to_owned(),
        "us" | "eu" => format!("aiplatform.{location}.rep.googleapis.com"),
        _ => format!("{location}-aiplatform.googleapis.com"),
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "a checked location keeps the host one valid DNS label, so this cannot fail"
    )]
    let mut root = Url::parse(&format!("https://{host}")).map_err(|_| ClientError::Location)?;
    root.path_segments_mut()
        .map_err(|()| ClientError::Location)?
        .extend([
            "v1",
            "projects",
            project.as_str(),
            "locations",
            location.as_str(),
            "publishers",
        ]);
    Ok(root)
}
