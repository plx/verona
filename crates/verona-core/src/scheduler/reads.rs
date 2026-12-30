//! What the `read` tool may read without asking anyone (#1385).
//!
//! The harness reads some files without a call of the model: the instruction
//! files and definitions of a checkout, and a file whose change it reports. [`UnaskedReads`]
//! says for each path whether a call of `read` would have shown it without a
//! question. The answer needs no session, so a start can ask before there is
//! one.

use verona_permissions::provenance::Observations;
use verona_types::BuiltinTool;

use super::{
    Access, Arc, CheckedPath, Effect, Matcher, MatcherError, Path, PathBases, PathBuf, PathPolicy,
    PermissionMode, Refusal, RuleSet, ToolInfo, decide_paths, require_utf8, stricter,
};
use verona_permissions::paths::PathViolation;
use verona_permissions::rule::{Layer, RuleExamples};
use verona_types::error::ErrorChain;

/// What the `read` tool may read without asking anyone.
pub(super) struct UnaskedReads {
    paths: Arc<PathPolicy>,
    /// The rules, compiled for each directory that they start from.
    places: Vec<Place>,
}

/// The rules as a session in `root` has them.
struct Place {
    /// Rules on a relative path start from here.
    root: PathBuf,
    matcher: Matcher,
}

/// Why `read` could not read a path without asking.
#[derive(Debug)]
pub(super) enum NotUnasked {
    /// The path policy refuses the path, or cannot resolve it.
    Path(PathViolation),
    /// A rule denies it or asks, or no rule can judge it.
    Rules(Refusal),
    /// An ignore file hides it or cannot be checked.
    Hidden(String),
}

impl NotUnasked {
    /// The reason, for a person to read. It names paths in full.
    pub(super) fn reason(&self) -> String {
        match self {
            Self::Path(violation) => ErrorChain::new(violation).to_string(),
            Self::Rules(refusal) => refusal.reason().to_owned(),
            Self::Hidden(reason) => reason.clone(),
        }
    }
}

impl UnaskedReads {
    /// The reads that `paths` and `rules` allow a session in the workspace of
    /// `paths`. With a `project`, a canonical directory, the rules must also
    /// allow them to a session there. `home` is where home-relative rules
    /// start from.
    pub(super) fn new(
        rules: &RuleSet,
        home: Option<&Path>,
        paths: Arc<PathPolicy>,
        project: Option<&Path>,
        observations: Observations,
    ) -> Result<Self, MatcherError> {
        let place = |root: &Path, rules: &RuleSet| {
            let bases = PathBases {
                workspace: Some(root.to_path_buf()),
                home: home.map(Path::to_path_buf),
            };
            let matcher = Matcher::new(rules, bases)?.with_observations(observations);
            Ok::<_, MatcherError>(Place {
                root: root.to_path_buf(),
                matcher,
            })
        };
        let workspace = paths.workspace();
        let mut places = vec![place(workspace, rules)?];
        if let Some(project) = project.filter(|project| *project != workspace) {
            places.push(place(project, &without_examples(rules))?);
        }
        Ok(Self { paths, places })
    }

    /// Checks `path`, an absolute path, against the path policy and the rules
    /// for `read`, which must allow it under each of its names.
    pub(super) fn check(&self, path: &Path) -> Result<CheckedPath, NotUnasked> {
        let checked = self
            .paths
            .check(path, Access::Read)
            .map_err(NotUnasked::Path)?;
        require_utf8("path", &checked).map_err(NotUnasked::Rules)?;
        for place in &self.places {
            place.check(path, &checked).map_err(NotUnasked::Rules)?;
        }
        Ok(checked)
    }
}

/// The rules without their examples. An example is about the session's own
/// workspace, where it has just been checked, and need not hold in another
/// directory.
fn without_examples(rules: &RuleSet) -> RuleSet {
    let mut rules = rules.clone();
    for layer in Layer::ALL {
        let mut own = rules.layer(layer).to_vec();
        for rule in &mut own {
            rule.examples = RuleExamples::default();
        }
        rules.replace_layer(layer, own);
    }
    rules
}

impl Place {
    fn check(&self, path: &Path, checked: &CheckedPath) -> Result<(), Refusal> {
        // Every mode lets a read-only tool run unless a rule denies or asks,
        // and such a rule holds in every mode.
        let mode = PermissionMode::Default;
        let read = ToolInfo::new(BuiltinTool::Read.name())
            .read_only()
            .path_arg("path");
        let arguments = |path: &Path| serde_json::json!({"path": path});
        let decide = |path| self.matcher.decide(&read, &arguments(path), mode);
        let given = stricter(
            decide(path.strip_prefix(&self.root).unwrap_or(path)),
            decide(path),
        );
        let canonical = arguments(checked.canonical());
        let decision = decide_paths(
            &self.matcher,
            &read,
            &canonical,
            checked.route(),
            given,
            mode,
        );
        if decision.effect == Effect::Allow {
            Ok(())
        } else {
            Err(Refusal::permission(decision.explanation()))
        }
    }
}
