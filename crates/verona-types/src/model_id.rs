//! [`ModelIdParts`], the one grammar of provider model ids, and
//! [`ClaudeParts`], the parts of a Claude model's name.
//!
//! Owned by #786: One parser for provider model ids.
//!
//! [`ModelIdParts`] splits any provider model id into its routing prefix,
//! platform prefix, base id and suffix, and a Claude id's name into its
//! model line, version and date ([`ClaudeParts`]). The catalog's base ids,
//! its Bedrock check, the model family, the Claude token estimator and
//! Vertex's choice of publisher all read ids through it.
//!
//! # Rules
//!
//! - Code in any crate that needs a part of a model id, such as a prefix,
//!   the base id, or a Claude id's line, version or date, reads it through
//!   [`ModelIdParts`] rather than slicing the text.
//! - A change to the grammar changes how the catalog, the family selection,
//!   the Claude tokenizer and Vertex read every model id. The table test in this
//!   file keeps a row for each provider's form, and a PR that changes the
//!   grammar says which ids now parse differently.

/// The parts of a provider model id, the one grammar every crate reads model
/// ids with.
///
/// A provider model id is the provider's own name for a model, as its API
/// expects it. Providers write the same model in different ways, so
/// [`ModelIdParts::parse`] splits any id into four slices that, in order,
/// spell it exactly:
///
/// 1. The **routing prefix**: everything up to and including the last `/`,
///    such as the `anthropic/` of the OpenRouter id
///    `anthropic/claude-sonnet-4.6`, or the `publishers/anthropic/models/` of
///    a Vertex resource name. Empty when the id has no `/`.
/// 2. The **platform prefix**: the run of segments after that, each made of
///    lowercase ASCII letters with single hyphens between them and ended by
///    a `.`. These are the region and vendor of an Amazon Bedrock id, such as
///    `anthropic.` in `anthropic.claude-sonnet-4-6` and `us.anthropic.` in
///    the cross-region inference profile `us.anthropic.claude-sonnet-4-6`.
///    A segment with a digit is not a platform, so `qwen2.5-coder` and
///    `gpt-4.1` have none.
/// 3. The **base id**: the model's own name, such as `claude-sonnet-4-6` or
///    `gpt-5`.
/// 4. The **suffix**: for a Claude id, the text that names a snapshot, alias
///    or platform revision of the base id rather than another model. It is
///    up to three optional pieces, which in order are a `-YYYYMMDD` date or
///    the `-latest` alias; a Bedrock version such as `-v1`; and everything
///    from the first `@` or `:`, such as Vertex's `@20251101`, the `:0` of
///    Bedrock's `-v1:0`, or an OpenRouter variant such as `:thinking`. Other
///    ids have an empty suffix, because their providers' conventions overlap
///    with model names: OpenAI dates its snapshots `-2024-08-06`, and
///    models.dev lists `gemini-flash-latest` as a model of its own.
///
/// The base id with its suffix is the id's **name**, the text after both
/// prefixes. A Claude id is one whose name starts with `claude-`. For such an
/// id, [`ModelIdParts::claude`] also returns its model line, version and
/// date as [`ClaudeParts`].
///
/// Every string parses: a part the id does not have is empty.
///
/// ```
/// use verona_types::ModelIdParts;
///
/// let id = ModelIdParts::parse("us.anthropic.claude-haiku-4-5-20251001-v1:0");
/// assert_eq!(id.routing(), "");
/// assert_eq!(id.platform(), "us.anthropic.");
/// assert_eq!(id.base(), "claude-haiku-4-5");
/// assert_eq!(id.suffix(), "-20251001-v1:0");
/// assert_eq!(id.name(), "claude-haiku-4-5-20251001-v1:0");
///
/// let claude = id.claude().unwrap();
/// assert_eq!(claude.line(), Some("haiku"));
/// assert_eq!(claude.version(), Some("4-5"));
/// assert_eq!(claude.date(), Some("20251001"));
///
/// let id = ModelIdParts::parse("openai/gpt-4o-2024-08-06");
/// assert_eq!((id.routing(), id.base(), id.suffix()), ("openai/", "gpt-4o-2024-08-06", ""));
/// assert!(id.claude().is_none());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelIdParts<'a> {
    routing: &'a str,
    platform: &'a str,
    name: &'a str,
    base_len: usize,
    claude: Option<ClaudeParts<'a>>,
}

impl<'a> ModelIdParts<'a> {
    /// Splits `id` into its parts.
    #[must_use]
    pub fn parse(id: &'a str) -> Self {
        let (routing, rest) = id.split_at(id.rfind('/').map_or(0, |slash| slash + 1));
        let (platform, name) = rest.split_at(platform_len(rest));
        if !name.starts_with(CLAUDE) {
            return Self {
                routing,
                platform,
                name,
                base_len: name.len(),
                claude: None,
            };
        }
        let (base_len, date) = claude_base(name);
        let base = &name[..base_len];
        let (line, version) = claude_line_and_version(base);
        Self {
            routing,
            platform,
            name,
            base_len,
            claude: Some(ClaudeParts {
                line,
                version,
                date,
            }),
        }
    }

    /// The routing prefix, through the last `/`, such as `anthropic/`.
    #[must_use]
    pub fn routing(&self) -> &'a str {
        self.routing
    }

    /// The platform prefix, with its final `.`, such as `us.anthropic.`.
    #[must_use]
    pub fn platform(&self) -> &'a str {
        self.platform
    }

    /// The text after both prefixes: the base id and the suffix.
    #[must_use]
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// The model's own name, without prefixes or suffix, such as
    /// `claude-sonnet-4-6`.
    #[must_use]
    pub fn base(&self) -> &'a str {
        &self.name[..self.base_len]
    }

    /// A Claude id's date, alias or platform revision, such as `-20251001`,
    /// `@20251101`, `-latest` or `-v1:0`. Empty for any other id.
    #[must_use]
    pub fn suffix(&self) -> &'a str {
        &self.name[self.base_len..]
    }

    /// The parts of a Claude model's name, when the name starts with
    /// `claude-`.
    #[must_use]
    pub fn claude(&self) -> Option<ClaudeParts<'a>> {
        self.claude
    }
}

/// The parts of a Claude id's name, from [`ModelIdParts::claude`].
///
/// Claude names put the model line first since Claude 4, as in
/// `claude-opus-4-5`, and last before that, as in `claude-3-5-sonnet`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeParts<'a> {
    line: Option<&'a str>,
    version: Option<&'a str>,
    date: Option<&'a str>,
}

impl<'a> ClaudeParts<'a> {
    /// The model line, such as `opus` or `sonnet`: the first part of the base
    /// id after `claude-` if it is a lowercase word, otherwise the last part
    /// if that is. `None` when neither is, as in `claude-2.1`.
    #[must_use]
    pub fn line(&self) -> Option<&'a str> {
        self.line
    }

    /// The version, as written, such as `4-5` or `3.7`: the rest of the base
    /// id after `claude-` and the line, when it is numbers of one to three
    /// digits joined by `-` or `.`. `None` otherwise, as in `claude-opus` or
    /// `claude-mythos-preview`.
    #[must_use]
    pub fn version(&self) -> Option<&'a str> {
        self.version
    }

    /// The snapshot date as `YYYYMMDD`, from a `-YYYYMMDD` or `@YYYYMMDD`
    /// suffix.
    #[must_use]
    pub fn date(&self) -> Option<&'a str> {
        self.date
    }
}

const CLAUDE: &str = "claude-";

/// The length of the platform prefix at the start of `rest`.
fn platform_len(rest: &str) -> usize {
    let mut len = 0;
    while let Some(segment) = rest[len..].split_once('.').map(|(segment, _)| segment) {
        let word = !segment.is_empty()
            && segment
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase()));
        if !word {
            break;
        }
        len += segment.len() + 1;
    }
    len
}

/// The length of a Claude name's base id, and the date its suffix names.
fn claude_base(name: &str) -> (usize, Option<&str>) {
    let mut end = name.find(['@', ':']).unwrap_or(name.len());
    let mut date = name[end..].strip_prefix('@').filter(|tail| is_date(tail));
    if let Some(at) = numbered_suffix(&name[..end], "-v") {
        end = at;
    }
    let head = &name[..end];
    if let Some(at) = head.rfind('-').filter(|&at| is_date(&head[at + 1..])) {
        date = Some(&head[at + 1..]);
        end = at;
    } else if let Some(alias) = head.strip_suffix("-latest") {
        end = alias.len();
    }
    (end, date)
}

/// Where `text` ends in `marker` followed by one or more ASCII digits.
fn numbered_suffix(text: &str, marker: &str) -> Option<usize> {
    let at = text.rfind(marker)?;
    let digits = &text[at + marker.len()..];
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(at)
}

/// Whether `text` is a `YYYYMMDD` date: eight ASCII digits.
fn is_date(text: &str) -> bool {
    text.len() == 8 && text.bytes().all(|b| b.is_ascii_digit())
}

/// The model line and version of a Claude base id.
fn claude_line_and_version(base: &str) -> (Option<&str>, Option<&str>) {
    let Some(rest) = base.strip_prefix(CLAUDE) else {
        return (None, None);
    };
    let is_word = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase());
    let (line, version) = match rest.split_once('-') {
        Some((first, version)) if is_word(first) => (Some(first), Some(version)),
        None if is_word(rest) => (Some(rest), None),
        _ => match rest.rsplit_once('-') {
            Some((version, last)) if is_word(last) => (Some(last), Some(version)),
            _ => (None, Some(rest)),
        },
    };
    (line, version.filter(|version| is_version(version)))
}

/// Whether `text` is one or more numbers of one to three digits, joined by
/// `-` or `.`. A longer number is a date or a build, not a version.
fn is_version(text: &str) -> bool {
    text.split(['-', '.'])
        .all(|part| (1..=3).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row per id. The first cell is the id with `|` between its routing
    /// prefix, platform prefix, base id and suffix. The second is a Claude
    /// id's line, version and date, `_` for a missing one, or empty for an id
    /// that is not a Claude id.
    const ROWS: &[(&str, &str)] = &[
        // Anthropic Messages API: aliases, dated snapshots, `-latest`, and
        // both orders of line and version.
        ("||claude-sonnet-4-6|", "sonnet 4-6 _"),
        ("||claude-opus-4-5|-20251101", "opus 4-5 20251101"),
        ("||claude-3-5-sonnet|-20241022", "sonnet 3-5 20241022"),
        ("||claude-3-5-haiku|-latest", "haiku 3-5 _"),
        ("||claude-3.7-sonnet|-latest", "sonnet 3.7 _"),
        ("||claude-opus-4|-20250514", "opus 4 20250514"),
        ("||claude-fable-5|", "fable 5 _"),
        ("||claude-opus|-latest", "opus _ _"),
        ("||claude-mythos-preview|", "mythos _ _"),
        ("||claude-haiku-4-x|", "haiku _ _"),
        ("||claude-opus-4-2025|", "opus _ _"),
        ("||claude-instant-1.2|", "instant 1.2 _"),
        ("||claude-2.1|", "_ 2.1 _"),
        ("||claude|-v1", "_ _ _"),
        // Amazon Bedrock: foundation ids, cross-region inference profiles and
        // other vendors.
        ("|anthropic.|claude-sonnet-4-6|", "sonnet 4-6 _"),
        ("|anthropic.|claude-opus-4-6|-v1", "opus 4-6 _"),
        (
            "|anthropic.|claude-opus-4-5|-20251101-v1:0",
            "opus 4-5 20251101",
        ),
        ("|us.anthropic.|claude-sonnet-4-6|", "sonnet 4-6 _"),
        (
            "|global.anthropic.|claude-haiku-4-5|-20251001-v1:0",
            "haiku 4-5 20251001",
        ),
        ("|us-gov.anthropic.|claude-sonnet-4-6|", "sonnet 4-6 _"),
        ("|amazon.|nova-pro-v1:0|", ""),
        ("|meta.|llama3-1-70b-instruct-v1:0|", ""),
        // Google Vertex AI: `@` versions and publisher resource names.
        ("||claude-opus-4-5|@20251101", "opus 4-5 20251101"),
        ("||claude-3-5-sonnet|-v2@20241022", "sonnet 3-5 20241022"),
        (
            "publishers/anthropic/models/||claude-opus-4-5|@20251101",
            "opus 4-5 20251101",
        ),
        ("||gemini-2.5-pro|", ""),
        // OpenRouter: routing prefixes and variants.
        ("anthropic/||claude-sonnet-4.6|", "sonnet 4.6 _"),
        ("anthropic/||claude-3.7-sonnet|:thinking", "sonnet 3.7 _"),
        ("openai/||o3-mini|", ""),
        ("meta-llama/||llama-3.3-70b-instruct:free|", ""),
        // OpenAI and models.dev: no suffix is split off another provider's id.
        ("||gpt-5|", ""),
        ("||gpt-4.1|", ""),
        ("||gpt-4o-2024-08-06|", ""),
        ("||o3|", ""),
        ("||chatgpt-4o-latest|", ""),
        ("||gemini-flash-latest|", ""),
        // A segment with a digit is not a platform.
        ("||qwen2.5-coder:32b|", ""),
        ("|||", ""),
    ];

    #[test]
    fn provider_model_ids_split_into_their_parts() {
        for &(split, claude) in ROWS {
            let id = split.replace('|', "");
            let parts = ModelIdParts::parse(&id);
            let found = [
                parts.routing(),
                parts.platform(),
                parts.base(),
                parts.suffix(),
            ]
            .join("|");
            assert_eq!(found, split, "{id}");
            assert_eq!(parts.name(), [parts.base(), parts.suffix()].concat());
            let found = parts.claude().map_or_else(String::new, |c| {
                [c.line(), c.version(), c.date()]
                    .map(|part| part.unwrap_or("_"))
                    .join(" ")
            });
            assert_eq!(found, claude, "{id}");
        }
    }
}
