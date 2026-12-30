//! A closed, immutable set of native command or view templates (#1583).
//!
//! The host resolves labels, kinds and visibility. This registry accepts
//! only the resulting source texts. It never searches paths, consults the
//! harness registry or runs the result of a render as a second template.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use minijinja::machinery::{Instruction, Span, Token, get_compiled_template, tokenize};
use minijinja::{Environment, ErrorKind, value::Serde};
use verona_types::{Blake3Digest, ByteSize, FrontMatter, escape::Escaped, resource::ResourceLabel};

use crate::template::{
    Limited, OUTPUT_BYTES, RenderProfile, TemplateDigest, TemplateId, TemplateRef, fits_context,
    profile_environment,
};

const SOURCE_BYTES: ByteSize = ByteSize::from_kib(256);
const MAX_INCLUDES: usize = 32;

/// A host-declared source. Do not register a manual, manifest or schema.
/// Command files keep their static front matter in the digest only.
#[derive(Clone, Copy)]
pub struct TemplateSource<'a> {
    /// Name visible to literal includes.
    pub id: &'a TemplateId,
    /// Complete UTF-8 source.
    pub text: &'a str,
}

impl fmt::Debug for TemplateSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateSource")
            .field("id", self.id)
            .finish_non_exhaustive()
    }
}

impl TemplateSource<'_> {
    fn reference(self) -> TemplateRef {
        TemplateRef {
            id: self.id.clone(),
            digest: TemplateDigest::of(self.text),
        }
    }
}

/// Stage at which the renderer refused the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfilePhase {
    /// Validating and compiling sources.
    Registration,
    /// Accepting a context and executing a compiled template.
    Rendering,
}

/// A diagnostic with no source text, dynamic names, parameters or output.
/// Even a nested `MiniJinja` error can carry values, so retain only its kind
/// and coordinates in the declared source.
#[derive(thiserror::Error)]
pub struct ProfileError {
    /// Selected by the host.
    pub profile: RenderProfile,
    /// Registration or rendering.
    pub phase: ProfilePhase,
    /// Bound resource.
    pub label: Box<ResourceLabel>,
    /// Host revision of the resource and its dependencies.
    pub revision: Blake3Digest,
    /// Root or included source.
    pub template: Box<TemplateId>,
    /// One-based line when available.
    pub line: Option<usize>,
    /// One-based column when available.
    pub column: Option<usize>,
    /// The permitted context root or a fixed top-level field.
    pub field: &'static str,
    /// Fixed explanation that cannot quote template values.
    pub reason: &'static str,
}

impl fmt::Debug for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Apply the same disclosure and size limits to either spelling.
        f.debug_tuple("ProfileError")
            .field(&format_args!("{self}"))
            .finish()
    }
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} failed for @{:.48}//{:.96}:{:.48} at {} in {}",
            self.profile.version(),
            match self.phase {
                ProfilePhase::Registration => "registration",
                ProfilePhase::Rendering => "rendering",
            },
            self.label.package.root.as_str(),
            self.label.package.path.as_str(),
            self.label.name.as_str(),
            self.revision,
            // Structured fields retain exact identities. A caller can
            // supply long or multi-line template ids even on a failed
            // registration, so bound and escape the displayed preview.
            Escaped::line(format_args!("{:.160}", self.template.as_str())),
        )?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
            if let Some(column) = self.column {
                write!(f, ":{column}")?;
            }
        }
        write!(f, " ({}): {}", self.field, self.reason)
    }
}

#[derive(Debug, Clone)]
struct Binding {
    profile: RenderProfile,
    label: ResourceLabel,
    revision: Blake3Digest,
}

impl Binding {
    fn error(&self, id: &TemplateId, phase: ProfilePhase, reason: &'static str) -> ProfileError {
        ProfileError {
            profile: self.profile,
            phase,
            label: Box::new(self.label.clone()),
            revision: self.revision,
            template: Box::new(id.clone()),
            line: None,
            column: None,
            field: "$",
            reason,
        }
    }
}

impl ProfileError {
    fn at(mut self, span: Span, offset: usize) -> Self {
        self.line = Some(usize::from(span.start_line) + offset);
        self.column = Some(usize::from(span.start_col) + 1);
        self
    }

    fn engine(mut self, error: &minijinja::Error, source: &str, offset: usize) -> Self {
        self.line = error.line().map(|line| line + offset);
        if let Some(range) = error.range()
            && let Some(prefix) = source.get(..range.start)
        {
            let line = prefix.rsplit_once('\n').map_or(prefix, |(_, tail)| tail);
            self.column = Some(line.chars().count() + 1);
            // Never derive a diagnostic path from a dynamic subscript or
            // quote an unrecognized field. The top-level names are fixed.
            let expression = source.get(range).unwrap_or_default().trim_start();
            for &field in self.profile.fields() {
                if expression.starts_with(field) {
                    self.field = field;
                }
            }
        }
        self
    }
}

/// A compiled native definition, including the source references to pin
/// even when an input takes a branch that skips an include.
///
/// V1.1 allows conditionals, loops, local macros, literal includes, the
/// `defined` test, compact `json`, positional `join`, `indent`, `attr_escape` and
/// `fenced`. These produce plain text without any guarantee of XML
/// validity or any special treatment of embedded markup. It accepts
/// up to 32 includes and 256 KiB of source including ids. Each render gets
/// up to 1 MiB of JSON at 32 levels and 65,536 nodes, 100,000 units of
/// `MiniJinja` fuel, a recursion limit of 32 and 256 KiB of UTF-8 output.
#[derive(Clone)]
pub struct ProfileTemplate {
    binding: Binding,
    template: TemplateRef,
    dependencies: Vec<TemplateRef>,
    environment: Environment<'static>,
    header_lines: usize,
}

impl fmt::Debug for ProfileTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProfileTemplate")
            .field("binding", &self.binding)
            .field("template", &self.template)
            .field("dependencies", &self.dependencies)
            .finish_non_exhaustive()
    }
}

impl ProfileTemplate {
    /// Register the root and every declared include once. The caller binds
    /// the package revision, profile version and context contract. Only a
    /// root command file has static front matter.
    ///
    /// # Errors
    ///
    /// Rejects a bad declaration, unsupported syntax, an unknown or cyclic
    /// include, a cross-profile read or a registration budget violation.
    pub fn register(
        profile: RenderProfile,
        label: ResourceLabel,
        revision: Blake3Digest,
        root: TemplateSource<'_>,
        dependencies: &[TemplateSource<'_>],
    ) -> Result<Self, ProfileError> {
        Self::compile(
            profile,
            label,
            revision,
            root,
            dependencies,
            profile == RenderProfile::Command,
        )
    }

    /// Register a text field explicitly selected from the static header of
    /// a command (#1595). A Markdown rule at the start of a goal is text,
    /// even if it would delimit front matter in a file.
    ///
    /// # Errors
    ///
    /// Applies the same syntax restrictions and budgets as the command body.
    pub fn command_field(
        label: ResourceLabel,
        revision: Blake3Digest,
        field: TemplateSource<'_>,
    ) -> Result<Self, ProfileError> {
        Self::compile(RenderProfile::Command, label, revision, field, &[], false)
    }

    fn compile(
        profile: RenderProfile,
        label: ResourceLabel,
        revision: Blake3Digest,
        root: TemplateSource<'_>,
        dependencies: &[TemplateSource<'_>],
        split_header: bool,
    ) -> Result<Self, ProfileError> {
        let binding = Binding {
            profile,
            label,
            revision,
        };
        let invalid = |id, reason| binding.error(id, ProfilePhase::Registration, reason);
        if dependencies.len() > MAX_INCLUDES {
            return Err(invalid(root.id, "too many includes"));
        }
        let mut sources = BTreeMap::new();
        let mut total = 0_usize;
        for source in std::iter::once(root).chain(dependencies.iter().copied()) {
            total = total
                .saturating_add(source.text.len())
                .saturating_add(source.id.as_str().len());
            if ByteSize::from_len(total) > SOURCE_BYTES {
                return Err(invalid(source.id, "source byte limit exceeded"));
            }
            if sources.insert(source.id.clone(), source).is_some() {
                return Err(invalid(source.id, "duplicate declaration"));
            }
        }
        let mut environment = profile_environment();
        let mut header_lines = 0;
        let mut graph = BTreeMap::new();
        for (id, source) in &sources {
            let mut body = source.text;
            let mut offset = 0;
            if id == root.id && split_header {
                // The splitter reports only an unclosed header. Keep this
                // diagnostic on the same source-safe path as syntax errors.
                let file = FrontMatter::split(body)
                    .map_err(|_unclosed| invalid(id, "unclosed static front matter"))?;
                body = file.body();
                header_lines = file.yaml().map_or(0, |yaml| yaml.lines().count() + 2);
                offset = header_lines;
            }
            let problem = |reason| invalid(id, reason);
            let syntax = |error| problem("invalid syntax").engine(&error, body, offset);
            let includes = check_tags(&environment, body, &sources, offset, problem, syntax)?;
            graph.insert(id.clone(), includes);
            environment
                .add_template_owned(id.to_string(), body.to_owned())
                .map_err(syntax)?;
            let template = environment.get_template(id.as_str()).map_err(syntax)?;
            check_code(&template, profile, offset, problem)?;
        }
        // Remove leaves in batches. Any remaining nodes depend on a cycle.
        while !graph.is_empty() {
            let leaves: BTreeSet<_> = graph
                .iter()
                .filter(|(_, edges)| edges.is_empty())
                .map(|(id, _)| id.clone())
                .collect();
            if leaves.is_empty() {
                return Err(invalid(root.id, "recursive include"));
            }
            graph.retain(|id, edges| {
                edges.retain(|edge| !leaves.contains(edge));
                !leaves.contains(id)
            });
        }
        sources.remove(root.id);
        Ok(Self {
            binding,
            template: root.reference(),
            dependencies: sources
                .into_values()
                .map(TemplateSource::reference)
                .collect(),
            environment,
            header_lines,
        })
    }

    /// Host-selected rendering profile.
    #[must_use]
    pub const fn profile(&self) -> RenderProfile {
        self.binding.profile
    }

    /// Absolute resource label.
    #[must_use]
    pub const fn label(&self) -> &ResourceLabel {
        &self.binding.label
    }

    /// Host-supplied revision.
    #[must_use]
    pub const fn revision(&self) -> Blake3Digest {
        self.binding.revision
    }

    /// Exact source reference, including a command's static front matter.
    #[must_use]
    pub const fn template_ref(&self) -> &TemplateRef {
        &self.template
    }

    /// References of all declared includes in registry id order.
    #[must_use]
    pub fn dependencies(&self) -> &[TemplateRef] {
        &self.dependencies
    }

    /// Render caller-validated JSON once. The profile checks the closed
    /// top-level shape and budgets independently of the caller's schema.
    ///
    /// # Errors
    ///
    /// A malformed context, an undefined value, a failed expression or any
    /// exhausted budget fails the whole render. No partial output escapes.
    pub fn render(&self, context: &serde_json::Value) -> Result<String, ProfileError> {
        let problem = |reason| {
            self.binding
                .error(&self.template.id, ProfilePhase::Rendering, reason)
        };
        if !self.profile().accepts(context) {
            return Err(problem("unexpected context fields"));
        }
        if !fits_context(context) {
            return Err(problem("context limit exceeded"));
        }
        let mut bytes = Vec::new();
        self.environment
            .get_template(self.template.id.as_str())
            .and_then(|template| {
                template.render_captured_to(Serde(context), Limited::new(&mut bytes, OUTPUT_BYTES))
            })
            .map_err(|error| self.failure(&error))?;
        // MiniJinja only writes UTF-8. Keep even a broken writer's bytes
        // out of diagnostics.
        String::from_utf8(bytes).map_err(|_private_bytes| problem("invalid output encoding"))
    }

    fn failure(&self, mut error: &minijinja::Error) -> ProfileError {
        while let Some(source) = error
            .source()
            .and_then(|cause| cause.downcast_ref::<minijinja::Error>())
        {
            error = source;
        }
        let reason = match error.kind() {
            ErrorKind::OutOfFuel => "work limit exceeded",
            ErrorKind::WriteFailure => "output byte limit exceeded",
            ErrorKind::UndefinedError => "undefined value",
            _ => "invalid expression or recursion limit exceeded",
        };
        let reference = self
            .dependencies
            .iter()
            .find(|reference| Some(reference.id.as_str()) == error.name())
            .unwrap_or(&self.template);
        let offset = if reference == &self.template {
            self.header_lines
        } else {
            0
        };
        let failure = self
            .binding
            .error(&reference.id, ProfilePhase::Rendering, reason);
        match self.environment.get_template(reference.id.as_str()) {
            Ok(template) => failure.engine(error, template.source(), offset),
            // Keep the original failure even if the source is unavailable.
            Err(_) => failure,
        }
    }
}

/// Use `MiniJinja`'s lexer, including its handling of comments, raw sections
/// and quoted strings. Check tag size before parsing a long operator chain.
/// A computed include must fail even if its last branch is a literal.
fn check_tags(
    env: &Environment<'_>,
    body: &str,
    sources: &BTreeMap<TemplateId, TemplateSource<'_>>,
    offset: usize,
    problem: impl Fn(&'static str) -> ProfileError,
    syntax: impl Fn(minijinja::Error) -> ProfileError,
) -> Result<BTreeSet<TemplateId>, ProfileError> {
    let mut tags = Vec::new();
    let mut includes = BTreeSet::new();
    // Each elif is another recursive conditional until its enclosing
    // endif. Count those frames alongside visibly nested statements.
    let mut nesting = Vec::<usize>::new();
    let mut start = Span::default();
    for token in tokenize(body, false, env.syntax().clone()) {
        let (token, span) = token.map_err(&syntax)?;
        let bad = |reason| problem(reason).at(start, offset);
        match token {
            Token::TemplateData(_) => {}
            Token::VariableStart | Token::BlockStart => start = span,
            Token::VariableEnd => tags.clear(),
            // Refuse repetition and concatenation before constant folding.
            // Both can produce lazy lists that a later operation formats
            // before it is charged for its output.
            Token::Plus | Token::Mul => {
                return Err(problem("unsupported sequence operator").at(span, offset));
            }
            Token::BlockEnd => {
                match tags.as_slice() {
                    [Token::Ident("include"), name] => {
                        let name = match name {
                            Token::Str(text) => *text,
                            Token::String(text) => text.as_ref(),
                            _ => return Err(bad("include must be a literal")),
                        };
                        let source = sources.get(name).ok_or_else(|| bad("undeclared include"))?;
                        includes.insert(source.id.clone());
                    }
                    [Token::Ident("for" | "if" | "macro"), ..] => nesting.push(1),
                    [Token::Ident("endfor" | "endif" | "endmacro"), ..] => {
                        nesting.pop();
                    }
                    [Token::Ident("elif"), ..] => {
                        let depth = nesting.last_mut().ok_or_else(|| bad("unexpected elif"))?;
                        *depth += 1;
                    }
                    [Token::Ident("else"), ..] => {}
                    _ => return Err(bad("unsupported statement")),
                }
                if nesting.iter().sum::<usize>() > 24 {
                    return Err(bad("statement nesting limit exceeded"));
                }
                tags.clear();
            }
            _ if tags.len() >= 96 => return Err(bad("expression limit exceeded")),
            _ => tags.push(token),
        }
    }
    Ok(includes)
}

/// Inspect the already compiled instructions, including local macros and
/// unevaluated branches. No renderer or host callbacks run at registration.
fn check_code(
    template: &minijinja::Template<'_, '_>,
    profile: RenderProfile,
    offset: usize,
    problem: impl Fn(&'static str) -> ProfileError,
) -> Result<(), ProfileError> {
    let code = &get_compiled_template(template).instructions;
    let instructions = || (0..).map_while(|i| code.get(i).map(|op| (i, op)));
    let mut locals = BTreeSet::new();
    let mut macros = BTreeSet::new();
    for (_, op) in instructions() {
        match op {
            Instruction::StoreLocal(name) => {
                locals.insert(*name);
            }
            Instruction::BuildMacro(name, ..) => {
                macros.insert(*name);
            }
            _ => {}
        }
    }
    for (i, op) in instructions() {
        let reason = match op {
            Instruction::Lookup(name)
                if *name != "loop"
                    && !profile.fields().contains(name)
                    && !locals.contains(name) =>
            {
                "name outside the profile"
            }
            Instruction::CallFunction(name, _) if !macros.contains(name) => "nonlocal function",
            Instruction::CallMethod(..)
            | Instruction::CallObject(..)
            | Instruction::FastRecurse => "unsupported call",
            // Dynamic collections can turn a missing lookup into null in
            // JSON, or hide it inside a join or nested display operation.
            Instruction::BuildMap(_) | Instruction::BuildList(_) | Instruction::BuildTuple(_) => {
                "dynamic collection"
            }
            Instruction::ApplyFilter(name, ..)
                if !matches!(*name, "join" | "indent" | "json" | "attr_escape" | "fenced") =>
            {
                "unsupported filter"
            }
            Instruction::PerformTest(name, ..) if *name != "defined" => "unsupported test",
            _ => continue,
        };
        let mut error = problem(reason);
        if let Some(span) = code.get_span(i) {
            error = error.at(span, offset);
        } else {
            error.line = code.get_line(i).map(|line| line + offset);
        }
        return Err(error);
    }
    Ok(())
}
