//! System prompt assembly: the preamble's instruction blocks.
//!
//! Owned by #79: Assemble the system prompt.
//!
//! [`assemble`] turns a [`SystemPromptInput`] into a [`SystemPrompt`]: an
//! ordered list of [`SystemBlock`]s, each rendered from a template and
//! carrying that template's [`TemplateRef`] so the journal can record which
//! text produced the preamble.
//!
//! Assembly is a pure function of the registry and the input. Nothing here
//! reads the clock, the environment, the file system, or git: the caller
//! gathers [`EnvironmentFacts`] and the tool guidance and passes them in.
//!
//! # Block order
//!
//! Blocks always come in the order of [`SystemBlockKind`], from the most
//! stable to the least, so that the longest possible prefix is shared
//! between requests and caches well:
//!
//! 1. [`Instructions`](SystemBlockKind::Instructions): the base instructions
//!    for the model family, ending with the section reserved for scope-tool
//!    guidance when some is given.
//! 2. [`Tools`](SystemBlockKind::Tools): guidance for the registered tools,
//!    sorted by tool name. Omitted when there are no tools.
//! 3. [`Environment`](SystemBlockKind::Environment): working directory,
//!    platform, date, and git state.
//!
//! # Per-family variants
//!
//! Each block has a section name (`base`, `tools`, `environment`). The
//! template for a section is `system/<family>/<section>.md` when the registry
//! holds one, and `system/<section>.md` otherwise. A variant can replace a
//! section outright or `extends` the default and override its blocks.
//! [`SYSTEM_TEMPLATES`] holds the embedded defaults and the variants for the
//! `claude` and `gpt` families; an override directory loaded into the
//! registry can add or replace any of them.

use std::path::PathBuf;

use minijinja::context;
use serde::{Deserialize, Serialize};

use crate::registry::TemplateRegistry;
use crate::template::{Rendered, TemplateError, TemplateRef};

/// The embedded system prompt templates, as `(id, source)` pairs.
///
/// Pass these to [`TemplateRegistry::from_embedded`], or use
/// [`system_registry`].
pub const SYSTEM_TEMPLATES: &[(&str, &str)] = &[
    (
        "system/base.md",
        include_str!("../templates/system/base.md"),
    ),
    (
        "system/tools.md",
        include_str!("../templates/system/tools.md"),
    ),
    (
        "system/environment.md",
        include_str!("../templates/system/environment.md"),
    ),
    (
        "system/claude/environment.md",
        include_str!("../templates/system/claude/environment.md"),
    ),
    (
        "system/gpt/base.md",
        include_str!("../templates/system/gpt/base.md"),
    ),
];

/// The section name of the base instructions template.
const BASE_SECTION: &str = "base";
/// The section name of the tool guidance template.
const TOOLS_SECTION: &str = "tools";
/// The section name of the environment facts template.
const ENVIRONMENT_SECTION: &str = "environment";

/// Creates a registry holding the embedded system prompt templates.
///
/// # Errors
///
/// Fails only if an embedded template does not parse, which the crate's
/// tests rule out.
pub fn system_registry() -> Result<TemplateRegistry, TemplateError> {
    TemplateRegistry::from_embedded(SYSTEM_TEMPLATES.iter().copied())
}

pub use verona_catalog::family::{InvalidModelFamily, ModelFamily};

/// Facts about the environment the agent runs in, gathered by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentFacts {
    /// The working directory. A path that is not valid UTF-8 is shown with
    /// replacement characters.
    pub working_directory: PathBuf,
    /// The platform, such as `linux` or `macos`.
    pub platform: String,
    /// The date the session started, as the caller formats it, such as
    /// `2026-12-10`.
    pub date: String,
    /// What is known about the working directory's git repository.
    pub git: GitFacts,
}

/// What is known about the git repository of the working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitFacts {
    /// The working directory is in a git working tree with this state.
    Repository(GitState),
    /// The working directory is not in a git repository.
    NoRepository,
    /// The git state could not be read, so whether the working directory is
    /// in a repository is unknown. The prompt says only that the state could
    /// not be read.
    Unavailable,
}

/// The git state of the working directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitState {
    /// The current branch, or `None` for a detached HEAD.
    pub branch: Option<String>,
    /// The commit HEAD points at, in whatever form the caller chose, or
    /// `None` in a repository with no commits.
    pub commit: Option<String>,
    /// Whether the working tree or index has uncommitted changes.
    pub uncommitted_changes: bool,
    /// Optional aggregate of staged, unstaged, untracked and conflicting changes.
    pub diff_summary: Option<String>,
}

/// The guidance section for one registered tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGuidance {
    /// The tool's name, as the model calls it.
    pub name: String,
    /// When and how to use the tool. Leading and trailing whitespace is
    /// trimmed when rendered.
    pub guidance: String,
}

/// Everything the system prompt is assembled from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPromptInput {
    /// The model family, which selects template variants.
    pub family: ModelFamily,
    /// Guidance for the scope tools, rendered in the section the base
    /// instructions reserve for it. `None` leaves the section out.
    pub scope_guidance: Option<String>,
    /// Guidance for the registered tools, in any order. Tool names must be
    /// unique.
    pub tools: Vec<ToolGuidance>,
    /// Facts about the environment.
    pub environment: EnvironmentFacts,
}

/// What a [`SystemBlock`] holds. The variants are listed in block order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemBlockKind {
    /// The base instructions, including any scope-tool guidance.
    Instructions,
    /// Guidance for the registered tools.
    Tools,
    /// Facts about the environment.
    Environment,
}

/// One rendered instruction block of the preamble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemBlock {
    /// What the block holds.
    pub kind: SystemBlockKind,
    /// The rendered text. It has no leading blank lines and ends with
    /// exactly one newline.
    pub text: String,
    /// The template the block was rendered from.
    pub template: TemplateRef,
    /// Other templates the render used, through `include`, `extends`, or
    /// `import`, in the order they were first loaded.
    pub dependencies: Vec<TemplateRef>,
}

/// The assembled system prompt: instruction blocks in a stable order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPrompt {
    /// The blocks, in [`SystemBlockKind`] order.
    pub blocks: Vec<SystemBlock>,
}

impl SystemPrompt {
    /// The block of the given kind, if the prompt has one.
    #[must_use]
    pub fn block(&self, kind: SystemBlockKind) -> Option<&SystemBlock> {
        self.blocks.iter().find(|block| block.kind == kind)
    }

    /// The whole prompt as one string: the blocks in order, separated by a
    /// blank line.
    #[must_use]
    pub fn text(&self) -> String {
        let texts: Vec<&str> = self
            .blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect();
        texts.join("\n")
    }
}

/// An error from assembling the system prompt.
#[derive(Debug, thiserror::Error)]
pub enum SystemPromptError {
    /// Two tools have the same name.
    #[error("tool {0:?} has more than one guidance section")]
    DuplicateTool(String),
    /// A template is missing or failed to render.
    #[error(transparent)]
    Template(#[from] TemplateError),
}

/// Assembles the system prompt from `input`, rendering templates from
/// `registry`.
///
/// The same registry and input always give the same prompt. See the
/// [module documentation](self) for the block order and how templates are
/// selected.
///
/// # Errors
///
/// Returns [`SystemPromptError::DuplicateTool`] if two tools share a name,
/// and [`SystemPromptError::Template`] if a section has no template or a
/// template fails to render.
pub fn assemble(
    registry: &TemplateRegistry,
    input: &SystemPromptInput,
) -> Result<SystemPrompt, SystemPromptError> {
    let family = &input.family;
    let mut blocks = Vec::with_capacity(3);

    let rendered = registry.render(
        &section_template(registry, family, BASE_SECTION),
        &context! {
            family => family.as_str(),
            scope_guidance => input.scope_guidance.as_deref(),
        },
    )?;
    blocks.push(block(SystemBlockKind::Instructions, rendered));

    let mut tools: Vec<&ToolGuidance> = input.tools.iter().collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(pair) = tools.windows(2).find(|pair| pair[0].name == pair[1].name) {
        return Err(SystemPromptError::DuplicateTool(pair[0].name.clone()));
    }
    if !tools.is_empty() {
        let tools: Vec<_> = tools
            .iter()
            .map(|tool| context! { name => &tool.name, guidance => &tool.guidance })
            .collect();
        let rendered = registry.render(
            &section_template(registry, family, TOOLS_SECTION),
            &context! { family => family.as_str(), tools },
        )?;
        blocks.push(block(SystemBlockKind::Tools, rendered));
    }

    let env = &input.environment;
    // `git` is set only for a repository, and `git_unavailable` only when the
    // state could not be read, so a template that predates the second
    // variable still renders the first two cases as before.
    let (git, git_unavailable) = match &env.git {
        GitFacts::Repository(git) => (
            Some(context! {
                branch => &git.branch,
                commit => &git.commit,
                uncommitted_changes => git.uncommitted_changes,
                diff_summary => &git.diff_summary,
            }),
            false,
        ),
        GitFacts::NoRepository => (None, false),
        GitFacts::Unavailable => (None, true),
    };
    let rendered = registry.render(
        &section_template(registry, family, ENVIRONMENT_SECTION),
        &context! {
            family => family.as_str(),
            working_directory => env.working_directory.to_string_lossy(),
            platform => &env.platform,
            date => &env.date,
            git,
            git_unavailable,
        },
    )?;
    blocks.push(block(SystemBlockKind::Environment, rendered));

    Ok(SystemPrompt { blocks })
}

/// The template id for `section`: the family's variant if the registry has
/// one, and the default otherwise.
fn section_template(registry: &TemplateRegistry, family: &ModelFamily, section: &str) -> String {
    let variant = format!("system/{family}/{section}.md");
    if registry.get(&variant).is_some() {
        variant
    } else {
        format!("system/{section}.md")
    }
}

/// Wraps a render as a block, normalizing the text to start with content and
/// end with exactly one newline.
fn block(kind: SystemBlockKind, rendered: Rendered) -> SystemBlock {
    let mut text = rendered
        .text
        .trim_start_matches(['\n', '\r'])
        .trim_end()
        .to_owned();
    text.push('\n');
    SystemBlock {
        kind,
        text,
        template: rendered.template,
        dependencies: rendered.dependencies,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::{TemplateDigest, TemplateOrigin};

    fn family(name: &str) -> ModelFamily {
        ModelFamily::new(name).expect("valid family")
    }

    fn input(family_name: &str) -> SystemPromptInput {
        SystemPromptInput {
            family: family(family_name),
            scope_guidance: Some("Open a scope for each subtask.".to_owned()),
            tools: vec![
                ToolGuidance {
                    name: "write".to_owned(),
                    guidance: "Create or replace a file.".to_owned(),
                },
                ToolGuidance {
                    name: "read".to_owned(),
                    guidance: "  Read a file.\n".to_owned(),
                },
            ],
            environment: EnvironmentFacts {
                working_directory: PathBuf::from("/work/project"),
                platform: "linux".to_owned(),
                date: "2026-12-10".to_owned(),
                git: GitFacts::Repository(GitState {
                    branch: Some("main".to_owned()),
                    commit: Some("abc1234".to_owned()),
                    uncommitted_changes: true,
                    diff_summary: None,
                }),
            },
        }
    }

    fn registry() -> TemplateRegistry {
        system_registry().expect("embedded templates parse")
    }

    fn kinds(prompt: &SystemPrompt) -> Vec<SystemBlockKind> {
        prompt.blocks.iter().map(|block| block.kind).collect()
    }

    #[test]
    fn embedded_templates_parse() {
        let registry = registry();
        assert_eq!(registry.len(), SYSTEM_TEMPLATES.len());
        for (id, source) in SYSTEM_TEMPLATES {
            let template = registry.get(id).expect("registered");
            assert_eq!(template.digest(), TemplateDigest::of(source));
        }
    }

    #[test]
    fn family_names_are_single_lowercase_segments() {
        for good in ["claude", "gpt", "gpt-5", "local_llm", "o3"] {
            assert_eq!(family(good).as_str(), good);
            assert_eq!(good.parse::<ModelFamily>(), Ok(family(good)));
        }
        for bad in ["", "Claude", "a/b", "..", ".", "a b", "gpt.5", "é"] {
            assert!(ModelFamily::new(bad).is_err(), "{bad:?} accepted");
        }
        let json = serde_json::to_string(&family("claude")).expect("serialize");
        assert_eq!(json, "\"claude\"");
        assert!(serde_json::from_str::<ModelFamily>("\"a/b\"").is_err());
    }

    #[test]
    fn blocks_come_in_kind_order() {
        let prompt = assemble(&registry(), &input("claude")).expect("assemble");
        assert_eq!(
            kinds(&prompt),
            [
                SystemBlockKind::Instructions,
                SystemBlockKind::Tools,
                SystemBlockKind::Environment
            ]
        );
    }

    #[test]
    fn same_input_same_output() {
        let first = assemble(&registry(), &input("gpt")).expect("assemble");
        let second = assemble(&registry(), &input("gpt")).expect("assemble");
        assert_eq!(first, second);
        assert_eq!(first.text(), second.text());
    }

    #[test]
    fn tool_order_does_not_matter() {
        let mut reversed = input("claude");
        reversed.tools.reverse();
        let a = assemble(&registry(), &input("claude")).expect("assemble");
        let b = assemble(&registry(), &reversed).expect("assemble");
        assert_eq!(a, b);
        let tools = &a.block(SystemBlockKind::Tools).expect("tools").text;
        let read = tools.find("## read").expect("read section");
        let write = tools.find("## write").expect("write section");
        assert!(read < write);
        assert!(tools.contains("## read\n\nRead a file.\n"));
    }

    #[test]
    fn duplicate_tools_are_rejected() {
        let mut dup = input("claude");
        dup.tools.push(ToolGuidance {
            name: "read".to_owned(),
            guidance: "Again.".to_owned(),
        });
        let err = assemble(&registry(), &dup).expect_err("duplicate");
        assert!(matches!(err, SystemPromptError::DuplicateTool(name) if name == "read"));
    }

    #[test]
    fn no_tools_means_no_tools_block() {
        let mut bare = input("claude");
        bare.tools.clear();
        let prompt = assemble(&registry(), &bare).expect("assemble");
        assert_eq!(
            kinds(&prompt),
            [SystemBlockKind::Instructions, SystemBlockKind::Environment]
        );
    }

    #[test]
    fn scope_guidance_fills_its_reserved_section() {
        let with = assemble(&registry(), &input("claude")).expect("assemble");
        let text = &with
            .block(SystemBlockKind::Instructions)
            .expect("block")
            .text;
        assert!(text.ends_with("# Scopes\n\nOpen a scope for each subtask.\n"));

        let mut none = input("claude");
        none.scope_guidance = None;
        let without = assemble(&registry(), &none).expect("assemble");
        let text = &without
            .block(SystemBlockKind::Instructions)
            .expect("block")
            .text;
        assert!(!text.contains("# Scopes"));
        assert!(!text.ends_with("\n\n"));
    }

    #[test]
    fn variants_are_selected_by_family() {
        let registry = registry();
        let template_of = |name: &str, kind| {
            let prompt = assemble(&registry, &input(name)).expect("assemble");
            let block = prompt.block(kind).expect("block").clone();
            (block.template.id, block.dependencies)
        };

        let (id, deps) = template_of("gpt", SystemBlockKind::Instructions);
        assert_eq!(id.as_str(), "system/gpt/base.md");
        assert_eq!(
            deps,
            [registry.template_ref("system/base.md").expect("base")]
        );
        let (id, _) = template_of("gpt", SystemBlockKind::Environment);
        assert_eq!(id.as_str(), "system/environment.md");

        let (id, deps) = template_of("claude", SystemBlockKind::Instructions);
        assert_eq!(id.as_str(), "system/base.md");
        assert_eq!(deps, Vec::<TemplateRef>::new());
        let (id, _) = template_of("claude", SystemBlockKind::Environment);
        assert_eq!(id.as_str(), "system/claude/environment.md");

        let (id, _) = template_of("unknown", SystemBlockKind::Instructions);
        assert_eq!(id.as_str(), "system/base.md");
    }

    #[test]
    fn blocks_carry_template_refs() {
        let registry = registry();
        let prompt = assemble(&registry, &input("claude")).expect("assemble");
        for block in &prompt.blocks {
            let registered = registry
                .get(block.template.id.as_str())
                .expect("registered");
            assert_eq!(block.template, registered.template_ref());
        }
    }

    #[test]
    fn overrides_replace_sections() {
        let mut registry = registry();
        registry
            .insert(
                "system/claude/tools.md",
                "Tools: {% for tool in tools %}{{ tool.name }} {% endfor %}\n",
                TemplateOrigin::Embedded,
            )
            .expect("insert");
        let prompt = assemble(&registry, &input("claude")).expect("assemble");
        let tools = prompt.block(SystemBlockKind::Tools).expect("tools");
        assert_eq!(tools.text, "Tools: read write\n");
        assert_eq!(tools.template.id.as_str(), "system/claude/tools.md");
    }

    #[test]
    fn missing_section_template_is_an_error() {
        let registry = TemplateRegistry::new();
        let err = assemble(&registry, &input("claude")).expect_err("missing");
        assert!(matches!(
            err,
            SystemPromptError::Template(TemplateError::Unknown(id)) if id == "system/base.md"
        ));
    }

    #[test]
    fn environment_without_git() {
        let mut no_git = input("gpt");
        no_git.environment.git = GitFacts::NoRepository;
        let prompt = assemble(&registry(), &no_git).expect("assemble");
        let env = &prompt
            .block(SystemBlockKind::Environment)
            .expect("env")
            .text;
        assert!(env.contains("not in a git repository"));
        assert!(!env.contains("Git branch"));

        let mut detached = input("gpt");
        detached.environment.git = GitFacts::Repository(GitState::default());
        let prompt = assemble(&registry(), &detached).expect("assemble");
        let env = &prompt
            .block(SystemBlockKind::Environment)
            .expect("env")
            .text;
        assert!(env.contains("- Git branch: none (detached HEAD)\n"));
        assert!(!env.contains("Git commit"));
        assert!(env.contains("- Uncommitted changes: no\n"));
    }

    #[test]
    fn unreadable_git_state_is_not_reported_as_a_missing_repository() {
        for (family, line) in [
            (
                "gpt",
                "- Git: the git state of the working directory could not be read\n",
            ),
            ("claude", "<git>git state could not be read</git>\n"),
        ] {
            let mut unavailable = input(family);
            unavailable.environment.git = GitFacts::Unavailable;
            let prompt = assemble(&registry(), &unavailable).expect("assemble");
            let env = &prompt
                .block(SystemBlockKind::Environment)
                .expect("env")
                .text;
            assert!(env.contains(line), "{env}");
            assert!(!env.contains("not in a git repository"), "{env}");
            assert!(!env.contains("not a git repository"), "{env}");
            assert!(!env.to_lowercase().contains("branch"), "{env}");

            let mut none = input(family);
            none.environment.git = GitFacts::NoRepository;
            let prompt = assemble(&registry(), &none).expect("assemble");
            let env = &prompt
                .block(SystemBlockKind::Environment)
                .expect("env")
                .text;
            assert!(!env.contains("could not be read"), "{env}");
        }
    }

    #[test]
    fn prompt_text_joins_blocks_with_blank_lines() {
        let prompt = assemble(&registry(), &input("claude")).expect("assemble");
        let text = prompt.text();
        assert!(text.contains("subtask.\n\n# Tools\n"));
        assert!(text.contains("Create or replace a file.\n\n<environment>\n"));
        assert!(text.ends_with("</environment>\n"));
    }
}
