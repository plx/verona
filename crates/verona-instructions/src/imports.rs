//! Recursive CLAUDE.md imports and same-directory instruction precedence (#170).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde::Deserialize;
use verona_types::AbsolutePath;

use crate::discover::Discovery;
use crate::{
    AGENTS_MD, CLAUDE_MD, Candidate, FileGate, InstructionScope, InstructionSnapshot, SearchPlan,
    SkippedFile, Verdict,
};

/// Why an import outside its importing file's root is skipped.
const EXTERNAL: &str = "external import requires host authorization: list the file in \
     `external_imports`, in your own [instructions] settings, to allow it";

/// Starts the reason why an entry of `external_imports` allows no file.
const ENTRY: &str = "an entry of `external_imports`, in the [instructions] settings,";

/// Maximum number of import edges from a discovered CLAUDE.md.
pub const MAX_IMPORT_DEPTH: usize = 4;

/// Last file in a directory takes precedence. User, root and descendant
/// directories keep their existing outermost-first order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Precedence {
    /// Read AGENTS.md first, then CLAUDE.md (the existing default).
    #[default]
    ClaudeLast,
    /// Read CLAUDE.md first, then AGENTS.md.
    AgentsLast,
}

impl Precedence {
    pub(crate) const fn file_names(self) -> [&'static str; 2] {
        match self {
            Self::ClaudeLast => [AGENTS_MD, CLAUDE_MD],
            Self::AgentsLast => [CLAUDE_MD, AGENTS_MD],
        }
    }
}

/// Instruction-file settings from the host and project.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InstructionSettings {
    /// External harness layouts available for discovery.
    pub sources: crate::layouts::HarnessSources,
    /// Same-directory order for discovered files.
    pub precedence: Precedence,
    /// Whether a session also loads the files that apply to a directory it
    /// reaches later (#797). The host reads this. The loader does not.
    pub nested: bool,
    /// Individual files the host permits outside the importing scope.
    pub external_imports: Vec<ExternalImport>,
}

/// One entry of [`InstructionSettings::external_imports`]: an absolute path, or
/// `~/` and a path from the home directory. No other entry can be made, so a
/// relative path is an error of the settings that hold it.
///
/// ```
/// use std::path::PathBuf;
/// use verona_instructions::imports::ExternalImport;
///
/// for entry in ["/home/me/notes/rules.md", "~/notes/rules.md"] {
///     assert!(ExternalImport::try_from(PathBuf::from(entry)).is_ok());
/// }
/// let refused = ExternalImport::try_from(PathBuf::from("notes/rules.md"));
/// assert_eq!(
///     refused.unwrap_err().to_string(),
///     r#""notes/rules.md" is neither an absolute path nor `~/` followed by a path"#
/// );
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "PathBuf")]
pub struct ExternalImport(Place);

/// Where the path of an [`ExternalImport`] starts.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    Absolute(AbsolutePath),
    /// The part after `~/`. It is relative and not empty.
    Home(PathBuf),
}

/// A path that is not an [`ExternalImport`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is neither an absolute path nor `~/` followed by a path")]
pub struct InvalidExternalImport(PathBuf);

impl TryFrom<PathBuf> for ExternalImport {
    type Error = InvalidExternalImport;

    fn try_from(entry: PathBuf) -> Result<Self, Self::Error> {
        let place = if let Ok(rest) = entry.strip_prefix("~") {
            let names_something = !rest.as_os_str().is_empty();
            names_something.then(|| Place::Home(rest.to_owned()))
        } else {
            // The error below says what an entry can be, and names it too.
            let absolute = AbsolutePath::try_from(entry.clone()).ok();
            absolute.map(Place::Absolute)
        };
        place.map(Self).ok_or(InvalidExternalImport(entry))
    }
}

impl ExternalImport {
    /// The file that the entry names. `None` for an entry with `~/` when the
    /// host has no home directory. A relative `home` is none, because it would
    /// name a file below whatever directory the process runs in.
    fn path(&self, home: Option<&Path>) -> Option<AbsolutePath> {
        match &self.0 {
            Place::Absolute(path) => Some(path.clone()),
            Place::Home(rest) => AbsolutePath::try_from(home?.join(rest)).ok(),
        }
    }

    /// The resolved path of the file that the entry allows, or why it allows
    /// none. `gate` is asked first, because its reason holds whether or not the
    /// file is there.
    fn file(&self, home: Option<&Path>, gate: &dyn FileGate) -> Result<PathBuf, String> {
        let path = self.path(home).ok_or("needs a home directory")?;
        if let Verdict::Skip { reason } = gate.entry_verdict(&path) {
            return Err(format!("allows nothing, because {reason}"));
        }
        let file = path.as_path().canonicalize().map_err(|error| {
            format!(
                "allows nothing, because it cannot be resolved: {error}. Correct the entry if it \
                 should name another file."
            )
        })?;
        // `Reader::visit` looks for the exact path of an import, so a directory
        // would allow none of the files in it.
        if file.is_dir() {
            let reason = "it leads to a directory. List each file by its own path.";
            return Err(format!("allows nothing, because {reason}"));
        }
        Ok(file)
    }

    /// The entry as the host wrote it.
    fn as_written(&self) -> PathBuf {
        match &self.0 {
            Place::Absolute(path) => path.as_path().to_owned(),
            Place::Home(rest) => Path::new("~").join(rest),
        }
    }
}

impl Default for InstructionSettings {
    fn default() -> Self {
        Self {
            sources: crate::layouts::HarnessSources::default(),
            precedence: Precedence::default(),
            nested: true,
            external_imports: Vec::new(),
        }
    }
}

impl InstructionSettings {
    /// The files that `external_imports` names, as absolute paths. An entry
    /// that needs a home directory is left out if there is none.
    pub(crate) fn listed(&self, home: Option<&Path>) -> impl Iterator<Item = AbsolutePath> {
        let entries = self.external_imports.iter();
        entries.filter_map(move |entry| entry.path(home))
    }

    /// What the entries of `external_imports` allow now. `gate` can refuse one.
    pub(crate) fn external_files(&self, home: Option<&Path>, gate: &dyn FileGate) -> ExternalFiles {
        let mut external = ExternalFiles::default();
        for entry in &self.external_imports {
            match entry.file(home, gate) {
                Ok(file) => {
                    external.allowed.insert(file);
                }
                Err(reason) => external.unusable.push(SkippedFile {
                    path: entry.as_written(),
                    scope: InstructionScope::User,
                    reason: format!("{ENTRY} {reason}"),
                }),
            }
        }
        external
    }
}

/// What the entries of [`InstructionSettings::external_imports`] come to for
/// one load.
#[derive(Default)]
pub(crate) struct ExternalFiles {
    /// The files that they allow, by their resolved paths.
    allowed: BTreeSet<PathBuf>,
    /// The entries that allow nothing. The load reports them as skipped.
    pub(crate) unusable: Vec<SkippedFile>,
}

/// Reads the discovered files and expands their `@` imports. A leading `~`
/// in an import expands to `home`, the host's home directory; with no home, such
/// an import is skipped. `external` is what the entries of `external_imports`
/// allow. `gate` decides about each file before it is opened, and cleans its
/// text.
pub(crate) fn read(
    plan: &SearchPlan,
    discovery: Discovery,
    external: ExternalFiles,
    home: Option<&Path>,
    excluded: HashSet<PathBuf>,
    cap: u64,
    gate: &dyn FileGate,
) -> InstructionSnapshot {
    let direct: HashMap<_, _> = discovery
        .roots
        .iter()
        .cloned()
        .enumerate()
        .rev()
        // absent-ok: `Reader::visit` resolves each file again and records why
        // it skips one.
        .filter_map(|(i, c)| Some((c.path.canonicalize().ok()?, (i, c))))
        .collect();
    let mut reader = Reader {
        direct,
        excluded,
        loaded: HashMap::new(),
        active: Vec::new(),
        expanded: HashMap::new(),
        external: external.allowed,
        home: home.map(Path::to_owned),
        groups: vec![Vec::new(); discovery.roots.len()],
        skipped: discovery.skipped,
        import_budget: cap,
        gate,
    };
    for (i, file) in discovery.roots.into_iter().enumerate() {
        let expand = file
            .path
            .file_name()
            .is_some_and(|name| name == CLAUDE_MD || name == "CLAUDE.local.md");
        // A user root may come from the native configuration directory or
        // the host's Claude/Codex directory. Confine descendants to the root
        // of the discovered alias, including when its file is a symlink.
        let root = match file.scope {
            InstructionScope::Project => Some(plan.root.clone()),
            InstructionScope::User => file
                .path
                .parent()
                // absent-ok: without a root, `Reader::visit` skips each import
                // that is not allowed by name, and says so.
                .and_then(|dir| dir.canonicalize().ok()),
        };
        reader.visit(file, i, expand, 0, root.as_deref());
    }
    // An entry can have the path of an instruction file. A reader who looks for
    // that file finds what became of it first.
    reader.skipped.extend(external.unusable);
    InstructionSnapshot::assemble(
        reader
            .groups
            .into_iter()
            .flatten()
            .filter(|entry| entry.new)
            .map(|entry| (entry.file, entry.bytes))
            .collect(),
        reader.skipped,
        cap,
        gate,
    )
}

#[derive(Clone)]
struct Entry {
    file: Candidate,
    bytes: Vec<u8>,
    new: bool,
}

struct Reader<'a> {
    direct: HashMap<PathBuf, (usize, Candidate)>,
    excluded: HashSet<PathBuf>,
    loaded: HashMap<PathBuf, (usize, usize)>,
    expanded: HashMap<(PathBuf, Option<PathBuf>), usize>,
    active: Vec<PathBuf>,
    external: BTreeSet<PathBuf>,
    home: Option<PathBuf>,
    groups: Vec<Vec<Entry>>,
    skipped: Vec<SkippedFile>,
    import_budget: u64,
    gate: &'a dyn FileGate,
}

impl Reader<'_> {
    fn visit(
        &mut self,
        file: Candidate,
        group: usize,
        expand: bool,
        depth: usize,
        root: Option<&Path>,
    ) {
        let scope = file.scope;
        let path = match file.path.canonicalize() {
            Ok(path) => path,
            Err(e) => {
                self.skip(file, e.to_string());
                return;
            }
        };
        if self.active.contains(&path) {
            self.skip(file, "instruction import cycle".into());
            return;
        }
        if depth > MAX_IMPORT_DEPTH {
            self.skip(
                file,
                format!("instruction import exceeds {MAX_IMPORT_DEPTH} hops"),
            );
            return;
        }
        if depth > 0 && !root.is_some_and(|r| path.starts_with(r)) && !self.external.contains(&path)
        {
            self.skip(file, EXTERNAL.into());
            return;
        }
        if !expand && self.excluded.contains(&path) {
            return;
        }
        let ((content_group, index), child_group) = if let Some(&location) = self.loaded.get(&path)
        {
            (location, group)
        } else {
            if let Verdict::Skip { reason } = self.gate.verdict(&file) {
                self.skip(file, reason);
                return;
            }
            let bytes = match self.bytes(&path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    // Report the name that led here. Another name for the same
                    // file gets its own record (#1213).
                    self.skip(file, e.to_string());
                    return;
                }
            };
            // A directly discovered file keeps its own place in precedence
            // order, even if an earlier file happens to import it first. The
            // place of a name that was skipped before is not taken, since the
            // text did not come by that name.
            let direct = self.direct.get(&path).filter(|(at, _)| *at >= group);
            let (group, file) = direct.cloned().unwrap_or((group, file));
            let location = (group, self.groups[group].len());
            self.groups[group].push(Entry {
                file,
                bytes,
                new: !self.excluded.contains(&path),
            });
            self.loaded.insert(path.clone(), location);
            (location, group)
        };
        let route = (path.clone(), root.map(Path::to_owned));
        if !expand
            || self
                .expanded
                .get(&route)
                .is_some_and(|&prior| prior <= depth)
        {
            return;
        }
        // A later, shorter route can reach descendants beyond an earlier
        // path's depth limit. Reuse the same bytes and provenance entry.
        self.expanded.insert(route, depth);
        let bytes = &self.groups[content_group][index].bytes;
        let paths = imports(&String::from_utf8_lossy(bytes));
        let parent = path.parent().unwrap_or(&path).to_owned();
        self.active.push(path.clone());
        for import in paths {
            let named = if let Ok(relative) = import.strip_prefix("~") {
                let Some(home) = &self.home else {
                    self.skip(
                        Candidate {
                            path: import,
                            scope,
                            importer: Some(path.clone()),
                        },
                        "instruction import needs a home directory".into(),
                    );
                    continue;
                };
                home.join(relative)
            } else {
                parent.join(import)
            };
            self.visit(
                Candidate {
                    path: named,
                    scope,
                    importer: Some(path.clone()),
                },
                child_group,
                true,
                depth + 1,
                root,
            );
        }
        self.active.pop();
    }

    fn bytes(&mut self, path: &Path) -> io::Result<Vec<u8>> {
        let metadata = path.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("instruction import is not a regular file"));
        }
        if self.direct.contains_key(path) {
            return std::fs::read(path);
        }
        // A reference to a large generated file must not allocate its entire
        // contents. Existing top-level files retain their full snapshot digests.
        if metadata.len() > self.import_budget {
            return Err(io::Error::other(
                "instruction import exceeds remaining byte budget",
            ));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(self.import_budget.saturating_add(1))
            .read_to_end(&mut bytes)?;
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.import_budget = self
            .import_budget
            .checked_sub(size)
            .ok_or_else(|| io::Error::other("instruction import exceeds remaining byte budget"))?;
        Ok(bytes)
    }

    fn skip(&mut self, file: Candidate, reason: String) {
        self.skipped.push(SkippedFile {
            path: file.path,
            scope: file.scope,
            reason,
        });
    }
}

#[derive(Clone, Copy)]
enum Boundary {
    Literal,
    Formatting,
    BlockQuote,
}

// Scan original source spans to keep backslash-escaped spaces intact. The
// Markdown parser recognizes inline, fenced and indented code for us.
fn imports(markdown: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut cursor = 0;
    // A plain filename may span several Markdown text events (underscores,
    // for example). Mask literal ranges, then scan the original visible text.
    let mut hidden = Vec::new();
    let mut quote_depth = 0;
    let mut previous_end = 0;
    for (event, span) in Parser::new(markdown).into_offset_iter() {
        // The quote marker is not visible text. A text or emphasis event can
        // begin immediately after it, including on continuation lines. The
        // event before it never ends with the marker, but it can be a tag, a
        // link or text that ends with a `>` of its own.
        if quote_depth > 0
            && previous_end != span.start
            && matches!(
                event,
                Event::Text(_) | Event::Start(Tag::Emphasis | Tag::Strong)
            )
            && markdown[..span.start].ends_with('>')
        {
            hidden.push((span.start - 1..span.start, Boundary::BlockQuote));
        }
        previous_end = span.end;
        match event {
            Event::Start(Tag::BlockQuote(_)) => quote_depth += 1,
            Event::End(TagEnd::BlockQuote(_)) => quote_depth -= 1,
            Event::Start(Tag::CodeBlock(_))
            | Event::Code(_)
            | Event::Html(_)
            | Event::InlineHtml(_) => hidden.push((span, Boundary::Literal)),
            Event::Start(tag @ (Tag::Emphasis | Tag::Strong))
                if markdown[span.clone()].contains('@') =>
            {
                let width = if tag == Tag::Strong { 2 } else { 1 };
                // In a heading that ends in a tab, the parser's span takes in
                // the whitespace after the closing marker.
                let end = span.start + markdown[span.clone()].trim_end().len();
                hidden.push((span.start..span.start + width, Boundary::Formatting));
                hidden.push((end - width..end, Boundary::Formatting));
            }
            _ => {}
        }
    }
    hidden.sort_unstable_by_key(|(span, _)| span.start);
    let mut preceding = None;
    for (span, boundary) in hidden {
        if span.start > cursor {
            let visible = &markdown[cursor..span.start];
            scan(visible, preceding, &mut paths);
            preceding = visible.chars().next_back();
        }
        match boundary {
            // An HTML block and an indented code block take in the end of their
            // last line, so what follows them is at the start of a line.
            Boundary::Literal if markdown[span.clone()].ends_with('\n') => {
                preceding = Some('\n');
            }
            Boundary::Literal => preceding = Some('`'),
            Boundary::Formatting => {}
            Boundary::BlockQuote => preceding = Some(' '),
        }
        cursor = cursor.max(span.end);
    }
    scan(&markdown[cursor..], preceding, &mut paths);
    paths
}

fn scan(raw: &str, preceding: Option<char>, paths: &mut Vec<PathBuf>) {
    for (offset, _) in raw.match_indices('@') {
        if raw[..offset]
            .chars()
            .next_back()
            .or(preceding)
            .is_some_and(|c| !c.is_whitespace() && !matches!(c, '(' | '['))
        {
            continue;
        }
        let mut path = String::new();
        let mut chars = raw[offset + 1..].chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' && chars.next_if_eq(&' ').is_some() {
                path.push(' ');
                continue;
            }
            if c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '<' | '>' | '`') {
                break;
            }
            path.push(c);
        }
        let path = path.trim_end_matches([',', ';', '.']);
        if !path.is_empty() {
            paths.push(PathBuf::from(path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn imports_are_text_only_and_backslash_spaces_survive_markdown_parsing() {
        let markdown = "Use @Design\\ Docs/a.md, @two.md. A contact user@example.com.\n\n`@inline` \"@quoted\" @\"quoted path\"\n\n~~~\n@fenced\n~~~\n\n    @indented\n";
        assert_eq!(
            imports(markdown),
            [PathBuf::from("Design Docs/a.md"), PathBuf::from("two.md")]
        );
    }
    #[test]
    fn formatted_visible_imports_keep_only_literal_filename_characters() {
        let text = "**Read @rules.md** and _@more_rules.md_ and ***@nested.md*** and `**@hidden**`";
        assert_eq!(
            imports(text),
            ["rules.md", "more_rules.md", "nested.md"].map(PathBuf::from)
        );
    }

    #[test]
    fn whitespace_after_a_formatted_import_in_a_heading_is_not_its_marker() {
        for (marker, end) in ["*", "_", "**", "__", "***"]
            .into_iter()
            .flat_map(|marker| ["", " ", "\t", " \t ", "\t\t", "\u{b}"].map(|end| (marker, end)))
        {
            let text = format!("# {marker}@é.md{marker}{end}\nnext");
            assert_eq!(imports(&text), [PathBuf::from("é.md")], "{text:?}");
        }
    }

    #[test]
    fn formatting_preserves_the_boundary_before_a_reference() {
        assert_eq!(
            imports(
                r#""**@quoted.md**" and '___@quoted2.md___' and word**@word.md** and (**@yes.md**)"#
            ),
            [PathBuf::from("yes.md")]
        );
    }

    #[test]
    fn blockquote_markers_delimit_visible_references_only() {
        let md =
            ">@one.md\n>**@two.md**\n>>@three.md\n> x>@word.md\n> `@code.md`\n\nplain>@ignored.md";
        assert_eq!(
            imports(md),
            ["one.md", "two.md", "three.md"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_tag_link_or_text_in_a_blockquote_does_not_delimit_a_reference() {
        for text in [
            "<b>@a.md</b>",
            "see <b>@a.md</b>",
            "see <br/>*@a.md*",
            "*see*<br>**@a.md**",
            "<https://example.com>@a.md",
            "x>*@a.md*",
            "see\n<b>@a.md</b>",
        ] {
            assert!(imports(text).is_empty(), "{text:?}");
            for marker in [">", "> ", ">>", "> > ", "- > "] {
                let quoted = format!("{marker}{text}");
                assert!(imports(&quoted).is_empty(), "{quoted:?}");
            }
        }
    }

    #[test]
    fn a_blockquote_marker_after_a_tag_still_delimits_a_reference() {
        for text in [
            "> <b>x</b>\n>@a.md",
            "> x <br>\n>*@a.md*",
            "> <https://example.com>  \n>@a.md",
            "> x>\\\n>@a.md",
            "> x>\n>\n>@a.md",
            "> <b>x</b>\n>>@a.md",
            "> <b> @a.md</b>",
        ] {
            assert_eq!(imports(text), [PathBuf::from("a.md")], "{text:?}");
        }
    }

    #[test]
    fn a_reference_on_the_line_after_a_block_is_at_the_start_of_a_line() {
        for block in [
            "<!-- @no.md -->",
            "<!--\n@no.md\n@no.md -->",
            "<div>@no.md</div>\n@no.md\n",
            "<pre>\n@no.md\n@no.md</pre>",
            "    @no.md",
            "\t@no.md\n\n    @no.md",
        ] {
            for end in ["\n", "\r\n"] {
                for (line, expected) in [
                    ("@a.md", &["a.md"][..]),
                    ("@a.md @b.md", &["a.md", "b.md"]),
                    ("*@a.md* @b.md", &["a.md", "b.md"]),
                    ("x@a.md", &[]),
                ] {
                    let text = format!("{block}\n{line}").replace('\n', end);
                    let expected: Vec<_> = expected.iter().map(PathBuf::from).collect();
                    assert_eq!(imports(&text), expected, "{text:?}");
                }
            }
        }
    }

    proptest! {
        #[test]
        fn markdown_code_does_not_expand_relative_imports(name in "[a-zA-Z0-9_-]{1,30}", ticks in 1_usize..6) {
            let span = "`".repeat(ticks);
            let text = format!("use {span}@{name}.md{span} then @{name}.md");
            prop_assert_eq!(imports(&text), vec![PathBuf::from(format!("{name}.md"))]);
        }
    }
}
