//! The CLI workspace trust prompt and host decision management (#184).

use std::{
    io::{self, BufRead, IsTerminal, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use clap::Args;
use verona_config::{
    layer::Layer,
    load::Config,
    paths::StorageLayout,
    schema::{BUILTIN_SECTIONS, PERMISSIONS, SectionScope},
};
use verona_permissions::trust::{TrustStatus, WorkspaceTrust};
use verona_types::{AbsolutePath, layout::PROJECT_MCP_MANIFEST};

use crate::{
    args::{OutputFormat, RunArgs},
    settings,
};

#[derive(Debug, Args)]
pub(crate) struct TrustArgs {
    /// Checkout or a directory inside it.
    #[arg(short = 'C', long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Show the exact checkout and its recorded trust status.
    #[arg(long, conflicts_with_all = ["yes", "revoke"])]
    status: bool,
    /// Trust this exact checkout without asking interactively.
    #[arg(long, conflicts_with = "revoke")]
    yes: bool,
    /// Revoke a previous decision and keep project execution disabled.
    #[arg(long)]
    revoke: bool,
}

pub(crate) fn run(args: &TrustArgs, out: &mut impl Write) -> Result<()> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let workspace = settings::workspace_trust(&cwd, &StorageLayout::from_env()?)?;
    if args.status {
        report(&workspace, out)
    } else {
        let decision = if args.yes || args.revoke {
            Some(args.yes)
        } else {
            ask(
                &workspace,
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )?
        };
        let Some(answer) = decision else {
            bail!("no trust decision received");
        };
        workspace
            .decide(answer)
            .context("saving the checkout's trust decision")?;
        // Exit code 1 alone would look as if nothing was saved.
        report(&workspace, out).context("saved the trust decision, but could not show it")
    }
}

fn report(workspace: &WorkspaceTrust, out: &mut impl Write) -> Result<()> {
    let status = match workspace.status()? {
        TrustStatus::Trusted => "trusted",
        TrustStatus::Declined => "declined",
        TrustStatus::Unknown => "untrusted (no decision)",
    };
    writeln!(out, "{} is {status}.", quoted_root(workspace))?;
    Ok(())
}

pub(crate) fn before_run(
    cwd: &AbsolutePath,
    layout: &StorageLayout,
    config: &mut Config,
    host: &Config,
    args: &RunArgs,
) -> Result<()> {
    if config.workspace_trusted()
        || !matches!(args.output_format, OutputFormat::Text)
        || args.prompt.as_deref().is_none_or(|prompt| prompt == "-")
        || !io::stdin().is_terminal()
        || !io::stderr().is_terminal()
    {
        return Ok(());
    }
    let workspace = settings::workspace_trust(cwd, layout)?;
    let requested = verona_permissions::section::default_mode(config)?;
    let ceiling = verona_permissions::section::default_mode(host)?;
    let widens_mode = requested.limited_by(ceiling) != requested;
    // Check only for file presence. The contents are off limits until grant.
    let claude_settings = settings::claude_execution(config, host)?
        && [".claude/settings.json", ".claude/settings.local.json"]
            .iter()
            .any(|file| workspace.root().join(file).is_file());
    if (widens_mode
        || requests_authority(config)
        || claude_settings
        || has_project_manifest(&workspace))
        && workspace.status()? == TrustStatus::Unknown
        && let Some(answer) = ask(
            &workspace,
            &mut io::stdin().lock(),
            &mut io::stderr().lock(),
        )?
    {
        workspace.decide(answer)?;
        config.set_workspace_trusted(answer);
    }
    Ok(())
}

fn has_project_manifest(workspace: &WorkspaceTrust) -> bool {
    workspace.root().join(PROJECT_MCP_MANIFEST).is_file()
}

/// Whether the project file or the checkout-local file sets a section or a
/// permission allow rule that takes effect only in a trusted checkout.
fn requests_authority(config: &Config) -> bool {
    config
        .layers()
        .iter()
        .filter(|layer| matches!(layer.layer(), Layer::Project | Layer::Local))
        .any(|layer| {
            let data = layer.values();
            if BUILTIN_SECTIONS.iter().any(|section| {
                section.scope == SectionScope::Trusted && data.contains_key(section.name)
            }) {
                return true;
            }
            // `permissions` has the scope `Any`, because only its allow rules
            // and a wider default mode need trust. `before_run` compares the
            // mode.
            let array = |key| {
                PERMISSIONS
                    .key([key])
                    .lookup(data)
                    .and_then(toml::Value::as_array)
            };
            array("allow").is_some_and(|rules| !rules.is_empty())
                || array("rules").is_some_and(|rules| {
                    rules.iter().any(|rule| {
                        rule.get("effect").and_then(toml::Value::as_str) == Some("allow")
                    })
                })
        })
}

fn quoted_root(workspace: &WorkspaceTrust) -> String {
    // Keep control characters in a checkout name on one terminal line.
    format!("\"{}\"", workspace.root().to_string_lossy().escape_debug())
}

fn ask(
    workspace: &WorkspaceTrust,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> io::Result<Option<bool>> {
    writeln!(
        out,
        "Trust checkout {} to configure hooks, servers, after-edit check commands, and tool permissions?",
        quoted_root(workspace)
    )?;
    loop {
        write!(out, "Trust this checkout [y/N]? ")?;
        out.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "yes" | "y" => return Ok(Some(true)),
            "" | "no" | "n" => return Ok(Some(false)),
            _ => writeln!(out, "Enter yes or no.")?,
        }
    }
}

#[test]
fn the_trust_prompt_checks_only_for_a_manifest_at_the_checkout_root() {
    let dir = tempfile::tempdir().unwrap();
    let layout = StorageLayout::under_home(dir.path().join("host"));
    let root = dir.path().join("checkout");
    let nested = root.join("sub");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join(".mcp.json"), "{}").unwrap();
    let workspace = settings::workspace_trust(&nested.try_into().unwrap(), &layout).unwrap();
    assert!(!has_project_manifest(&workspace));
    std::fs::write(root.join(".mcp.json"), "unparsed until trusted").unwrap();
    assert!(has_project_manifest(&workspace));
}

#[test]
fn a_checkout_asks_for_trust_when_it_sets_a_section_that_needs_it() {
    use verona_config::{layer::LayerData, schema::Schema};

    let asks = |layer, text: &str| {
        let data = LayerData::from_toml(layer, "config.toml", text).unwrap();
        requests_authority(&Config::from_layers(Schema::builtin(), vec![data]).unwrap())
    };
    for layer in [Layer::Project, Layer::Local] {
        for text in ["[checks]\nafter_edit = 'make'", "[hooks]", "[lsp]", "[mcp]"] {
            assert!(asks(layer, text), "{layer:?}: {text}");
        }
        // These take effect without trust, or never from a checkout.
        for text in ["[roles]", "[permissions]\ndeny = ['Bash']", "[sandbox]"] {
            assert!(!asks(layer, text), "{layer:?}: {text}");
        }
        assert!(asks(layer, "[permissions]\nallow = ['Bash']"));
        assert!(asks(layer, "[[permissions.rules]]\neffect = 'allow'"));
        assert!(!asks(layer, "[[permissions.rules]]\neffect = 'deny'"));
    }
    assert!(!asks(Layer::User, "[checks]\nafter_edit = 'make'"));
}

#[test]
fn the_trust_prompt_names_what_trust_turns_on() {
    let dir = tempfile::tempdir().unwrap();
    let layout = StorageLayout::under_home(dir.path().join("host"));
    let cwd = dir.path().to_owned().try_into().unwrap();
    let workspace = settings::workspace_trust(&cwd, &layout).unwrap();
    let mut prompt = Vec::new();
    assert_eq!(
        ask(&workspace, &mut &b"y\n"[..], &mut prompt).unwrap(),
        Some(true)
    );
    let prompt = String::from_utf8(prompt).unwrap();
    for kind in [
        "hooks",
        "servers",
        "after-edit check commands",
        "tool permissions",
    ] {
        assert!(prompt.contains(kind), "{kind}: {prompt}");
    }
}
