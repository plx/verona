//! The list tool: show a directory tree without drowning the context.
//!
//! Owned by #82: Glob and list tools.
//!
//! [`ListTool`] walks a directory to a capped depth with the shared ignore
//! rules ([`IgnoreOptions`] and [`PathVisibility`]) and reports each entry's
//! path relative to the workspace root, in path order: a directory comes right
//! before its contents, and siblings sort by name. Directories end in `/` and
//! symbolic links in `@`; links are listed but not followed.
//!
//! When there are more entries than the entry cap allows, shallower entries
//! are kept first, so a cut listing still shows the top of the tree. The
//! result then ends with a notice naming the directories whose entries were
//! left out, and how many each lost. Another notice says how many entries the
//! model may not see, without names.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ignore::Error;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_exec::env::FileKind;
use verona_tools::context::ToolContext;
use verona_tools::meta::{FileAccess, ToolMeta};
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::BuiltinTool;

use crate::glob::{
    WalkLimit, environment, excluded_schema, incomplete_schema, missing, parse_args, resolve_dir,
    run_blocking, unless_cancelled, walk_errors_notice, walk_options,
};
use crate::ignore::IgnoreOptions;
use crate::visibility::{PathVisibility, VisibleWalk};

/// The most directories a truncation notice names.
const MAX_NAMED_DIRS: usize = 8;

/// Settings for [`ListTool`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListConfig {
    /// The ignore rules applied unless a call sets `include_ignored`.
    pub ignore: IgnoreOptions,
    /// Which paths the model may see, whatever a call sets.
    pub visibility: PathVisibility,
    /// How many levels a call lists when it does not set `depth`.
    pub default_depth: usize,
    /// The most levels a call visits. Deeper requests are lowered to it.
    pub max_depth: usize,
    /// How many entries a call returns when it does not set `limit`.
    pub default_limit: usize,
    /// The most entries a call returns. Larger requests are lowered to
    /// it.
    pub max_limit: usize,
    /// The most directory entries one call visits. A walk that reaches it
    /// stops, and the result says the listing is incomplete.
    pub max_scanned: usize,
}

impl Default for ListConfig {
    fn default() -> Self {
        Self {
            ignore: IgnoreOptions::default(),
            visibility: PathVisibility::default(),
            default_depth: 2,
            max_depth: 10,
            default_limit: 200,
            max_limit: 1000,
            max_scanned: 50_000,
        }
    }
}

/// Lists a directory's entries to a capped depth.
///
/// The call context must carry an `Arc<dyn Environment>` with host files
/// because the walk reads the local file system directly to
/// apply ignore rules as it goes.
#[derive(Clone, Debug)]
pub struct ListTool {
    config: ListConfig,
    depth: WalkLimit,
    limit: WalkLimit,
}

impl Default for ListTool {
    fn default() -> Self {
        Self::with_config(ListConfig::default())
    }
}

impl ListTool {
    /// A list tool with the default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A list tool with these settings.
    ///
    /// # Panics
    /// A host must supply positive defaults and maxima for depth and entry count.
    #[must_use]
    pub const fn with_config(config: ListConfig) -> Self {
        let depth = WalkLimit::new(config.default_depth, config.max_depth);
        let limit = WalkLimit::new(config.default_limit, config.max_limit);
        Self {
            config,
            depth,
            limit,
        }
    }

    /// The tool's settings.
    #[must_use]
    pub const fn config(&self) -> &ListConfig {
        &self.config
    }
}

/// The arguments of one list call.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default, deserialize_with = "WalkLimit::argument")]
    depth: Option<usize>,
    #[serde(default, deserialize_with = "WalkLimit::argument")]
    limit: Option<usize>,
    #[serde(default)]
    include_ignored: bool,
}

const LIST_DESCRIPTION: &str = "\
Lists the files and directories in a directory, and in its subdirectories down to `depth` levels.

Entries are shown one per line as paths relative to the workspace root, in path order: each directory \
comes right before its contents. Directories end in `/` and symbolic links in `@`. Directories at the \
deepest level are shown but not expanded.

Hidden entries and entries excluded by .gitignore or .ignore files are skipped unless \
`include_ignored` is true. Entries that you may not see are always left out, and a notice \
says how many.

At most `limit` entries are returned. When there are more, shallower entries are kept first and the \
result names the directories whose entries were left out; list one of those directories to see them. \
Use the glob tool to find files by name pattern.";

#[async_trait]
impl Tool for ListTool {
    fn name(&self) -> &'static str {
        BuiltinTool::List.name()
    }

    fn description(&self) -> &'static str {
        LIST_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The directory to list, absolute or relative to the workspace root. Defaults to the workspace root.",
                },
                "depth": self.depth.schema("How many levels to list. A depth of 1 lists only the directory's own entries."),
                "limit": self.limit.schema("The most entries to return."),
                "include_ignored": {
                    "type": "boolean",
                    "description": "Also list hidden entries and entries excluded by .gitignore or .ignore files. Defaults to false.",
                },
            },
            "additionalProperties": false,
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "entries": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "kind": {"type": "string", "enum": ["file", "dir", "symlink", "other"]},
                            "depth": {"type": "integer", "minimum": 1},
                        },
                        "required": ["path", "kind", "depth"],
                    },
                    "description": "The entries returned, with paths relative to the workspace root, in path order.",
                },
                "total": {
                    "type": "integer",
                    "description": "How many entries were found, including those not returned.",
                },
                "truncated": {
                    "type": "boolean",
                    "description": "Whether some entries were left out.",
                },
                "incomplete": incomplete_schema(),
                "excluded": excluded_schema(),
                "depth": {"type": "integer", "description": "The depth listed."},
            },
            "required": ["entries", "total", "truncated", "incomplete", "excluded", "depth"],
        }))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_files(FileAccess::Walk)
    }

    fn missing_path_text(&self, given: &str, _displayed: &str) -> Option<String> {
        Some(missing(given))
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: ListArgs = parse_args(args)?;
        let depth = self.depth.resolve("depth", args.depth)?;
        let limit = self.limit.resolve("limit", args.limit)?;

        let env = environment(ctx)?;
        let path_arg = args.path.as_deref().unwrap_or(".");
        let dir = resolve_dir(env.as_ref(), path_arg).await?;
        let ignore = walk_options(&self.config.ignore, args.include_ignored);
        let filter = &self.config.visibility;
        let visible = unless_cancelled(ctx, filter.walk(env.as_ref(), &dir, path_arg)).await?;
        ctx.check_cancelled()?;

        let scan = ListScan {
            read_filter: ctx.read_filter(),
            visible: visible.clone(),
            ignore,
            depth,
            max_scanned: self.config.max_scanned,
        };
        let cancel = ctx.cancellation().clone();
        let walked = unless_cancelled(ctx, run_blocking(move || scan.run(&cancel))).await?;
        let listing = select(&dir, walked.entries, limit);

        let mut text = String::new();
        if listing.shown.is_empty() {
            let shown_dir = env.roots().display(&dir);
            let _ = if walked.excluded == 0 {
                write!(text, "`{shown_dir}` is empty.")
            } else {
                write!(text, "`{shown_dir}` has no entries to show.")
            };
            if !args.include_ignored {
                text.push_str(
                    " Hidden and ignored entries were skipped; set `include_ignored` to list them too.",
                );
            }
        }
        let mut lines = Vec::with_capacity(listing.shown.len());
        let mut structured = Vec::with_capacity(listing.shown.len());
        for entry in &listing.shown {
            let path = env.roots().display(&entry.path);
            lines.push(format!("{path}{}", kind_suffix(entry.kind)));
            structured.push(json!({
                "path": path,
                "kind": kind_name(entry.kind),
                "depth": entry.depth,
            }));
        }
        text.push_str(&lines.join("\n"));

        let truncated = listing.total > listing.shown.len();
        if truncated {
            let _ = write!(
                text,
                "\n\n[Showing {} of {} entries; deeper entries were cut first.",
                listing.shown.len(),
                listing.total,
            );
            if !listing.omitted.is_empty() {
                text.push_str(" Not shown: ");
                let named: Vec<String> = listing
                    .omitted
                    .iter()
                    .take(MAX_NAMED_DIRS)
                    .map(|(path, count)| format!("{count} in {}/", env.roots().display(path)))
                    .collect();
                text.push_str(&named.join(", "));
                let rest = listing.omitted.len().saturating_sub(MAX_NAMED_DIRS);
                if rest > 0 {
                    let _ = write!(text, ", and more in {rest} other directories");
                }
                text.push('.');
            }
            text.push_str(" List a subdirectory or raise `limit` to see more.]");
        }
        if walked.incomplete {
            let _ = write!(
                text,
                "\n\n[Stopped after visiting {} entries, so the listing is incomplete. List a subdirectory or lower `depth`.]",
                self.config.max_scanned,
            );
        }
        if let Some(notice) = visible.notice(walked.excluded) {
            let _ = write!(text, "\n\n[{notice}]");
        }
        let unreadable = visible.unreadable_notice();
        for notice in visible.unread_rules_notice().iter().chain(&unreadable) {
            let _ = write!(text, "\n\n[{notice}]");
        }
        if let Some(notice) =
            walk_errors_notice(env.roots(), walked.errors, walked.first_error.as_ref())
        {
            let _ = write!(text, "\n\n{notice}");
        }

        Ok(ToolResult::text(text).with_structured(json!({
            "entries": structured,
            "total": listing.total,
            "truncated": truncated,
            "incomplete": walked.incomplete || unreadable.is_some(),
            "excluded": walked.excluded,
            "depth": depth,
        })))
    }
}

/// The suffix that marks an entry's kind in a text listing: `/` for a
/// directory, `@` for a symbolic link, and nothing for anything else.
///
/// Other listings shown to the model, such as a directory attachment, call
/// it too, so the marks agree everywhere.
#[must_use]
pub const fn kind_suffix(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Dir => "/",
        FileKind::Symlink => "@",
        FileKind::File | FileKind::Other => "",
    }
}

/// The kind's name in the structured result.
const fn kind_name(kind: FileKind) -> &'static str {
    match kind {
        FileKind::File => "file",
        FileKind::Dir => "dir",
        FileKind::Symlink => "symlink",
        FileKind::Other => "other",
    }
}

/// One entry found by a list walk.
#[derive(Debug)]
struct Entry {
    path: PathBuf,
    /// 1 for the listed directory's own entries.
    depth: usize,
    kind: FileKind,
}

/// One list walk, ready to run on a blocking thread.
struct ListScan {
    read_filter: Option<std::sync::Arc<dyn verona_tools::context::ReadPathFilter>>,
    visible: VisibleWalk,
    ignore: IgnoreOptions,
    depth: usize,
    max_scanned: usize,
}

/// What a list walk found.
#[derive(Debug, Default)]
struct Walked {
    /// Every entry, in walk order.
    entries: Vec<Entry>,
    /// Whether the walk stopped at the scan limit.
    incomplete: bool,
    /// How many entries the walk left out because the model may not see them.
    excluded: usize,
    /// How many errors the walk met.
    errors: usize,
    /// The first of them.
    first_error: Option<Error>,
}

impl ListScan {
    fn run(self, cancel: &CancellationToken) -> Result<Walked, ToolError> {
        let walk = self
            .ignore
            .filtered_walk(&self.visible, self.read_filter, |builder| {
                builder
                    .follow_links(false)
                    .max_depth(Some(self.depth))
                    .sort_by_file_name(Ord::cmp);
            })?;

        let mut walked = Walked::default();
        for entry in walk {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    walked.errors += 1;
                    walked.first_error.get_or_insert(err);
                    continue;
                }
            };
            if entry.depth() == 0 {
                walked.excluded += self.visible.hidden_in(&entry, Some(self.depth));
                continue;
            }
            if walked.entries.len() >= self.max_scanned {
                walked.incomplete = true;
                break;
            }
            walked.excluded += self.visible.hidden_in(&entry, Some(self.depth));
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            walked.entries.push(Entry {
                depth: entry.depth(),
                kind: FileKind::from(file_type),
                path: entry.into_path(),
            });
        }
        Ok(walked)
    }
}

/// The entries chosen for display.
#[derive(Debug)]
struct Listing {
    /// The entries shown, in walk order.
    shown: Vec<Entry>,
    /// How many entries were found.
    total: usize,
    /// For each shown directory (or the listed one) that lost entries, how
    /// many entries below it were left out, sorted by path.
    omitted: Vec<(PathBuf, usize)>,
}

/// Keeps at most `limit` entries, shallowest first and then in walk order,
/// and counts what was left out under its nearest shown directory.
fn select(dir: &Path, entries: Vec<Entry>, limit: usize) -> Listing {
    let total = entries.len();
    if total <= limit {
        return Listing {
            shown: entries,
            total,
            omitted: Vec::new(),
        };
    }

    let mut order: Vec<usize> = (0..total).collect();
    order.sort_by_key(|&index| (entries[index].depth, index));
    let mut keep = vec![false; total];
    for &index in &order[..limit] {
        keep[index] = true;
    }

    let shown_dirs: HashSet<&Path> = entries
        .iter()
        .zip(&keep)
        .filter(|(entry, kept)| **kept && entry.kind == FileKind::Dir)
        .map(|(entry, _)| entry.path.as_path())
        .collect();
    let mut omitted: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for (entry, _) in entries.iter().zip(&keep).filter(|(_, kept)| !**kept) {
        let anchor = entry
            .path
            .ancestors()
            .skip(1)
            .find(|ancestor| *ancestor == dir || shown_dirs.contains(ancestor));
        if let Some(anchor) = anchor {
            *omitted.entry(anchor.to_path_buf()).or_default() += 1;
        }
    }

    let shown = entries
        .into_iter()
        .zip(keep)
        .filter_map(|(entry, kept)| kept.then_some(entry))
        .collect();
    Listing {
        shown,
        total,
        omitted: omitted.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use crate::glob::tests::{ONE_LEFT_OUT, Workspace, context, hermetic};
    #[cfg(unix)]
    use crate::{glob::tests::one_unread, visibility::tests::SPOILED};

    use super::*;

    /// A repository with ignored, hidden, agent-ignored and nested entries.
    fn sample_repo() -> Workspace {
        let dir = Workspace::new();
        dir.mkdir(".git");
        dir.write(".gitignore", "target/\n*.log\n");
        dir.write(".veronaignore", "secrets/\n");
        dir.write("Cargo.toml", "\n");
        dir.write("debug.log", "\n");
        dir.write("src/lib.rs", "\n");
        dir.write("src/tools/glob.rs", "\n");
        dir.write("src/tools/list.rs", "\n");
        dir.write("src/a-b.rs", "\n");
        dir.write("target/debug/out", "\n");
        dir.write("secrets/key", "\n");
        dir.write("tests/one.rs", "\n");
        dir.write("tests/two.rs", "\n");
        dir.write("tests/three.rs", "\n");
        dir
    }

    fn tool() -> ListTool {
        ListTool::with_config(ListConfig {
            ignore: hermetic(),
            ..ListConfig::default()
        })
    }

    async fn list(root: &Path, args: Value) -> ToolResult {
        match tool().call(&context(root), args).await {
            Ok(result) => result,
            Err(err) => err.into_result(),
        }
    }

    #[tokio::test]
    async fn lists_two_levels_in_path_order_with_ignore_rules() {
        let repo = sample_repo();
        let result = list(repo.path(), json!({})).await;
        assert!(!result.is_error, "{}", result.joined_text());
        assert_eq!(
            result.joined_text(),
            [
                "Cargo.toml",
                "src/",
                "src/a-b.rs",
                "src/lib.rs",
                "src/tools/",
                "tests/",
                "tests/one.rs",
                "tests/three.rs",
                "tests/two.rs",
                "",
                ONE_LEFT_OUT,
            ]
            .join("\n")
        );
        let structured = result.structured.expect("structured");
        assert_eq!(structured["total"], 9);
        assert_eq!(structured["truncated"], false);
        assert_eq!(structured["depth"], 2);
        assert_eq!(structured["excluded"], 1);
        assert_eq!(
            structured["entries"][1],
            json!({"path": "src", "kind": "dir", "depth": 1})
        );
    }

    #[tokio::test]
    async fn depth_limits_the_walk() {
        let repo = sample_repo();
        let result = list(repo.path(), json!({"depth": 1})).await;
        assert_eq!(
            result.joined_text(),
            format!("Cargo.toml\nsrc/\ntests/\n\n{ONE_LEFT_OUT}")
        );
        let result = list(repo.path(), json!({"path": "src", "depth": 5})).await;
        assert_eq!(
            result.joined_text(),
            "src/a-b.rs\nsrc/lib.rs\nsrc/tools/\nsrc/tools/glob.rs\nsrc/tools/list.rs"
        );
    }

    #[tokio::test]
    async fn include_ignored_shows_hidden_and_gitignored_but_not_agent_ignored() {
        let repo = sample_repo();
        let result = list(repo.path(), json!({"depth": 1, "include_ignored": true})).await;
        assert_eq!(
            result.joined_text(),
            format!(
                ".gitignore\n.veronaignore\nCargo.toml\ndebug.log\nsrc/\ntarget/\ntests/\n\n{ONE_LEFT_OUT}"
            )
        );
    }

    #[tokio::test]
    async fn an_ignored_directory_can_be_listed_by_name() {
        let repo = sample_repo();
        let result = list(repo.path(), json!({"path": "target"})).await;
        assert_eq!(result.joined_text(), "target/debug/\ntarget/debug/out");
    }

    #[tokio::test]
    async fn cap_keeps_shallow_entries_and_names_what_was_cut() {
        let repo = sample_repo();
        let result = list(repo.path(), json!({"depth": 3, "limit": 5})).await;
        assert!(!result.is_error);
        assert_eq!(
            result.joined_text(),
            format!(
                "Cargo.toml\nsrc/\nsrc/a-b.rs\nsrc/lib.rs\ntests/\n\n\
                 [Showing 5 of 11 entries; deeper entries were cut first. \
                 Not shown: 3 in src/, 3 in tests/. \
                 List a subdirectory or raise `limit` to see more.]\n\n{ONE_LEFT_OUT}"
            )
        );
        let structured = result.structured.expect("structured");
        assert_eq!(structured["total"], 11);
        assert_eq!(structured["truncated"], true);
    }

    #[tokio::test]
    async fn cutting_the_top_level_counts_against_the_listed_directory() {
        let repo = sample_repo();
        let result = list(repo.path(), json!({"limit": 1})).await;
        assert!(
            result
                .joined_text()
                .starts_with("Cargo.toml\n\n[Showing 1 of 9 entries; deeper entries were cut first. Not shown: 8 in ./."),
            "{}",
            result.joined_text()
        );
    }

    #[tokio::test]
    async fn scan_limit_stops_the_walk_with_a_notice() {
        let repo = sample_repo();
        let tool = ListTool::with_config(ListConfig {
            ignore: hermetic(),
            max_scanned: 2,
            ..ListConfig::default()
        });
        let result = tool
            .call(&context(repo.path()), json!({}))
            .await
            .expect("runs");
        assert_eq!(
            result.joined_text(),
            format!(
                "Cargo.toml\nsrc/\n\n[Stopped after visiting 2 entries, so the listing is incomplete. \
                 List a subdirectory or lower `depth`.]\n\n{ONE_LEFT_OUT}"
            )
        );
        assert_eq!(result.structured.expect("structured")["incomplete"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symbolic_links_are_marked_and_not_followed() {
        let repo = sample_repo();
        std::os::unix::fs::symlink(repo.path().join("src"), repo.path().join("link"))
            .expect("symlink");
        let result = list(repo.path(), json!({"depth": 2})).await;
        let text = result.joined_text();
        assert!(text.contains("\nlink@\n"), "{text}");
        assert!(!text.contains("link/"), "{text}");
    }

    /// The count covers each directory the listing goes into, and only those.
    #[tokio::test]
    async fn a_listing_counts_the_hidden_entries_and_names_none() {
        let repo = sample_repo();
        repo.write("src/.veronaignore", "*.key\n");
        repo.write("src/one.key", "x");
        repo.write("src/two.key", "x");
        repo.write("src/tools/three.key", "x");
        for (depth, excluded) in [(1, 1), (2, 3), (3, 4)] {
            let result = list(repo.path(), json!({"depth": depth})).await;
            let text = result.joined_text();
            for hidden in ["secrets", ".key"] {
                assert!(!text.contains(hidden), "{text}");
            }
            let structured = result.structured.expect("structured");
            assert_eq!(structured["excluded"], excluded, "depth {depth}");
        }

        repo.write("vault/.veronaignore", "*\n");
        repo.write("vault/key", "x");
        let args = json!({"path": "vault", "include_ignored": true});
        assert_eq!(
            list(repo.path(), args).await.joined_text(),
            "`vault` has no entries to show.\n\n\
             [Left out 2 entries that a .veronaignore file excludes.]"
        );
    }

    /// A listing goes on past an unreadable ignore file below its start. It
    /// shows the directory and nothing in it, and says so.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_ignore_file_leaves_out_its_directory() {
        for (problem, spoil) in SPOILED {
            let repo = sample_repo();
            spoil(&repo.path().join("src/tools/.veronaignore"));
            for (args, expected) in [
                (
                    json!({"path": "src", "depth": 3}),
                    format!(
                        "src/a-b.rs\nsrc/lib.rs\nsrc/tools/\n\n{}",
                        one_unread("src/tools/.veronaignore", problem)
                    ),
                ),
                // Not one that the listing does not come to.
                (
                    json!({"path": "src", "depth": 1}),
                    "src/a-b.rs\nsrc/lib.rs\nsrc/tools/".to_owned(),
                ),
            ] {
                let incomplete = args["depth"] == 3;
                let result = list(repo.path(), args).await;
                assert_eq!(result.joined_text(), expected);
                let structured = result.structured.expect("structured");
                assert_eq!(structured["incomplete"], incomplete);
                assert_eq!(structured["excluded"], 0);
            }
            let result = list(repo.path(), json!({"path": "src/tools"})).await;
            assert!(result.is_error, "{}", result.joined_text());

            // Of several, the notice names the first, in path order.
            spoil(&repo.path().join("tests/.veronaignore"));
            let text = list(repo.path(), json!({"depth": 3})).await.joined_text();
            assert!(
                text.ends_with(&format!(
                    "\n\n[Left out everything in 2 directories, because their ignore files \
                     cannot be read. First: `src/tools/.veronaignore`: {problem}. Ask the user \
                     to fix or remove them.]"
                )),
                "{text}"
            );
        }
    }

    /// The notice names one file for a directory, under the name that the
    /// model used, however many names the directory has.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_listing_through_a_link_names_an_unreadable_ignore_file_once() {
        let repo = Workspace::new();
        repo.mkdir("pub/sub/.veronaignore");
        repo.write("pub/sub/x", "x\n");
        std::os::unix::fs::symlink("pub", repo.path().join("a")).expect("link");
        let result = list(repo.path(), json!({"path": "a", "depth": 2})).await;
        assert_eq!(
            result.joined_text(),
            format!(
                "a/sub/\n\n{}",
                one_unread("a/sub/.veronaignore", "it is a directory")
            )
        );
    }

    /// A listing through a link shows nothing that the link's other names
    /// hide.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_listing_through_a_chain_of_links_hides_what_each_name_hides() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write(".veronaignore", "vault/private/\n");
        repo.write("pub/private/x", "x\n");
        repo.write("pub/open", "x\n");
        symlink("pub", repo.path().join("vault")).expect("link");
        symlink("vault", repo.path().join("a")).expect("link");
        for path in ["vault", "a"] {
            let result = list(repo.path(), json!({"path": path})).await;
            assert_eq!(
                result.joined_text(),
                format!("{path}/open\n\n{ONE_LEFT_OUT}")
            );
        }
        let result = list(repo.path(), json!({"path": "a/private"})).await;
        assert!(
            result.joined_text().starts_with(
                "Permission denied: `a/private` follows symbolic links through a path"
            ),
            "{}",
            result.joined_text()
        );

        // A link that leads to a hidden file is listed by its own name, and
        // not followed.
        symlink("vault/private/x", repo.path().join("alias")).expect("link");
        let result = list(repo.path(), json!({"depth": 1})).await;
        assert_eq!(result.joined_text(), "a@\nalias@\npub/\nvault@");
    }

    #[tokio::test]
    async fn empty_directory_says_so() {
        let repo = sample_repo();
        repo.mkdir("empty");
        let result = list(repo.path(), json!({"path": "empty"})).await;
        assert!(!result.is_error);
        assert_eq!(
            result.joined_text(),
            "`empty` is empty. Hidden and ignored entries were skipped; set `include_ignored` to list them too."
        );
    }

    #[tokio::test]
    async fn bad_arguments_and_paths_are_errors() {
        let repo = sample_repo();
        let cases = [
            (
                json!({"depth": 0}),
                "Invalid arguments: `depth` must be at least 1",
            ),
            (
                json!({"limit": 0}),
                "Invalid arguments: `limit` must be at least 1",
            ),
            (
                json!({"bogus": true}),
                "Invalid arguments: unknown field `bogus`",
            ),
            (json!({"path": "missing"}), "`missing` does not exist."),
            (
                json!({"path": "Cargo.toml"}),
                "`Cargo.toml` is a file, not a directory.",
            ),
            (
                json!({"path": ".."}),
                "Permission denied: `..` is outside the workspace",
            ),
        ];
        for (args, expected) in cases {
            let result = list(repo.path(), args.clone()).await;
            assert!(result.is_error, "{args}");
            assert!(
                result.joined_text().starts_with(expected),
                "{args}: {}",
                result.joined_text()
            );
        }
    }

    #[test]
    #[should_panic(expected = "walk defaults and ceilings must be positive")]
    fn walk_limits_reject_a_zero_host_default_before_registration() {
        #[expect(clippy::let_underscore_must_use, reason = "the call panics")]
        let _ = ListTool::with_config(ListConfig {
            default_depth: 0,
            ..ListConfig::default()
        });
    }

    #[test]
    fn definition_is_read_only_and_schema_matches_config() {
        let definition = tool().definition();
        assert_eq!(definition.name.as_str(), "list");
        assert_eq!(
            definition.meta,
            ToolMeta::read_only().with_files(FileAccess::Walk)
        );
        assert_eq!(
            definition.input_schema["properties"]["depth"]["maximum"],
            usize::MAX
        );
        assert!(definition.output_schema.is_some());
    }

    #[tokio::test]
    async fn walk_limits_agree_with_the_compiled_schema_and_bound_the_results() {
        use crate::glob::{GlobConfig, GlobTool};
        use verona_tools::validate::CompiledSchema;

        let repo = Workspace::new();
        for file in [
            "a.txt",
            "b.txt",
            "c.txt",
            "dir/inner.txt",
            "dir/sub/deep.txt",
        ] {
            repo.write(file, "");
        }
        let ctx = context(repo.path());
        let glob = GlobTool::with_config(GlobConfig {
            ignore: hermetic(),
            max_limit: 2,
            ..GlobConfig::default()
        });
        let list = ListTool::with_config(ListConfig {
            ignore: hermetic(),
            max_limit: 2,
            default_depth: 5,
            max_depth: 2,
            ..ListConfig::default()
        });
        let cases: [(&dyn Tool, _, _, _); 3] = [
            (&glob, "limit", json!({"pattern":"*.txt"}), "paths"),
            (&list, "limit", json!({}), "entries"),
            (&list, "depth", json!({}), "depth"),
        ];
        for (tool, field, base, output) in cases {
            let schema = tool.input_schema();
            let compiled = CompiledSchema::compile(&schema).unwrap();
            for (value, expected) in [
                (None, Some(2)),
                (Some(json!(0)), None),
                (Some(json!(1)), Some(1)),
                (Some(json!(2)), Some(2)),
                (Some(json!(3)), Some(2)),
                (Some(json!(usize::MAX)), Some(2)),
                (Some(json!(1.0)), Some(1)),
                (Some(json!(0.0)), None),
                (Some(json!(5e1)), Some(2)),
                (Some(json!(1.5)), None),
                (Some(json!(-1)), None),
                (Some(json!("1")), None),
                (Some(Value::Null), None),
                (Some(json!(2.0_f64.powi(64))), None),
                (Some(json!(1e30)), None),
            ] {
                let mut args = base.clone();
                if let Some(value) = value {
                    args[field] = value;
                }
                let valid = compiled.validate(&args).is_ok();
                let result = tool.call(&ctx, args.clone()).await;
                assert_eq!(valid, result.is_ok(), "{} {args}: {result:?}", tool.name());
                assert_eq!(valid, expected.is_some(), "{} {args}", tool.name());
                if let Some(n) = expected {
                    let data = result.unwrap().structured.unwrap();
                    if field == "depth" {
                        assert_eq!(data[output], n);
                        assert_eq!(data["total"], if n == 1 { 4 } else { 6 });
                    } else {
                        assert_eq!(data[output].as_array().unwrap().len(), n);
                    }
                }
            }
            let description = schema["properties"][field]["description"].as_str().unwrap();
            assert!(description.contains("Defaults to 2."), "{description}");
            assert!(description.contains("above 2 are clamped"), "{description}");
        }
    }
}
