//! Vertex publisher and deployment selection (#223).

use url::Url;
use verona_provider::request::ModelId;

use super::ClientError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Publisher {
    Claude,
    Gemini,
}

impl Publisher {
    pub(super) fn for_model(model: &ModelId) -> Option<Self> {
        let name = model.as_str();
        let (family, suffix) = name.split_once('-')?;
        let (id, version) = match suffix.split_once('@') {
            Some((id, version)) => (id, Some(version)),
            None => (suffix, None),
        };
        if !id.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
        {
            return None;
        }
        match family {
            "claude"
                if version
                    .is_none_or(|s| s.len() == 8 && s.bytes().all(|c| c.is_ascii_digit())) =>
            {
                Some(Self::Claude)
            }
            "gemini" if version.is_none() => Some(Self::Gemini),
            _ => None,
        }
    }

    pub(super) fn url(self, root: &Url, model: &ModelId) -> Result<Url, ClientError> {
        let (publisher, method) = match self {
            Self::Claude => ("anthropic", "streamRawPredict"),
            Self::Gemini => ("google", "streamGenerateContent"),
        };
        let mut url = root.clone();
        url.path_segments_mut()
            .map_err(|()| ClientError::Endpoint)?
            .extend([publisher, "models", &format!("{model}:{method}")]);
        if self == Self::Gemini {
            url.set_query(Some("alt=sse"));
        }
        Ok(url)
    }
}

fn label(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

// The host configures a project ID or number and location, never a URL to
// which Application Default Credentials could be forwarded.
pub(super) fn root(project: &str, location: &str) -> Result<Url, ClientError> {
    let id = (6..=30).contains(&project.len()) && label(project);
    let number = (1..=20).contains(&project.len()) && project.bytes().all(|c| c.is_ascii_digit());
    if !(id || number) || !label(location) || location.len() > 52 {
        return Err(ClientError::Endpoint);
    }
    let host = match location {
        "global" => "aiplatform.googleapis.com".to_owned(),
        "us" | "eu" => format!("aiplatform.{location}.rep.googleapis.com"),
        _ => format!("{location}-aiplatform.googleapis.com"),
    };
    let mut root = Url::parse(&format!("https://{host}")).map_err(|_| ClientError::Endpoint)?;
    root.path_segments_mut()
        .map_err(|()| ClientError::Endpoint)?
        .extend([
            "v1",
            "projects",
            project,
            "locations",
            location,
            "publishers",
        ]);
    Ok(root)
}
