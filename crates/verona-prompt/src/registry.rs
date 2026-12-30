//! The template registry: templates by id, embedded defaults plus overrides.
//!
//! Owned by #59: Template engine with versioned templates.
//!
//! A [`TemplateRegistry`] maps template ids to source text. Defaults are
//! compiled into the binary (usually with `include_str!`) and added with
//! [`TemplateRegistry::from_embedded`] or [`TemplateRegistry::insert`]. An
//! override directory can then replace any default, or add new templates, by
//! holding a file at the id's relative path: the template `system/base.md`
//! is overridden by `<dir>/system/base.md`.
//!
//! [`TemplateRegistry::render`] returns the text together with the
//! [`TemplateRef`] of the template and of every template it pulled in through
//! `include`, `extends`, or `import`, so the journal can record exactly which
//! text produced an entry. Inside a template, other templates are named by
//! their full registry id.

mod profile;

pub use profile::{ProfileError, ProfilePhase, ProfileTemplate, TemplateSource};

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use minijinja::value::{Serde, Value};
use serde::Serialize;

use crate::template::{
    Rendered, TemplateDigest, TemplateError, TemplateId, TemplateOrigin, TemplateRef,
    new_environment,
};

/// A template held by a [`TemplateRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredTemplate {
    id: TemplateId,
    source: Arc<str>,
    digest: TemplateDigest,
    origin: TemplateOrigin,
}

impl RegisteredTemplate {
    /// The template's id.
    #[must_use]
    pub fn id(&self) -> &TemplateId {
        &self.id
    }

    /// The template's source text.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The digest of the source text.
    #[must_use]
    pub fn digest(&self) -> TemplateDigest {
        self.digest
    }

    /// Where the source text came from.
    #[must_use]
    pub fn origin(&self) -> &TemplateOrigin {
        &self.origin
    }

    /// The reference to record in the journal for this template.
    #[must_use]
    pub fn template_ref(&self) -> TemplateRef {
        TemplateRef {
            id: self.id.clone(),
            digest: self.digest,
        }
    }
}

/// Templates by id, ready to render.
///
/// Cloning is cheap: clones share the template table until one of them is
/// changed.
#[derive(Debug, Clone, Default)]
pub struct TemplateRegistry {
    templates: Arc<BTreeMap<TemplateId, RegisteredTemplate>>,
}

impl TemplateRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry holding the given embedded `(id, source)` pairs.
    ///
    /// # Errors
    ///
    /// Fails if an id is invalid or a source does not parse.
    pub fn from_embedded<'a>(
        templates: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, TemplateError> {
        let mut registry = Self::new();
        for (id, source) in templates {
            registry.insert(id, source, TemplateOrigin::Embedded)?;
        }
        Ok(registry)
    }

    /// Adds a template, replacing any template with the same id.
    ///
    /// The source is parsed now, so a syntax error surfaces here rather than
    /// at the first render. Returns the template that was replaced, if any.
    ///
    /// # Errors
    ///
    /// Fails if the id is invalid or the source does not parse.
    pub fn insert(
        &mut self,
        id: &str,
        source: impl Into<String>,
        origin: TemplateOrigin,
    ) -> Result<Option<RegisteredTemplate>, TemplateError> {
        self.insert_id(TemplateId::new(id)?, source, origin)
    }

    /// Adds or replaces a template whose id has already been checked.
    ///
    /// # Errors
    ///
    /// Fails if the source does not parse.
    pub fn insert_id(
        &mut self,
        id: TemplateId,
        source: impl Into<String>,
        origin: TemplateOrigin,
    ) -> Result<Option<RegisteredTemplate>, TemplateError> {
        let source: String = source.into();
        new_environment()
            .add_template_owned(id.to_string(), source.clone())
            .map_err(|source| TemplateError::Syntax {
                id: id.to_string(),
                source,
            })?;
        let template = RegisteredTemplate {
            id: id.clone(),
            digest: TemplateDigest::of(&source),
            source: source.into(),
            origin,
        };
        Ok(Arc::make_mut(&mut self.templates).insert(id, template))
    }

    /// Loads every file under `dir` as a template, replacing defaults with
    /// the same id.
    ///
    /// A file's id is its path relative to `dir`, with `/` separators. Files
    /// and directories whose names start with `.` are skipped. A missing
    /// directory loads nothing. Returns the ids loaded, in sorted order.
    ///
    /// # Errors
    ///
    /// Fails if `dir` exists but is not a readable directory, if a file is
    /// not UTF-8 or cannot be read, or if an id or template is invalid.
    /// Nothing is changed when loading fails.
    pub fn load_overrides(&mut self, dir: &Path) -> Result<Vec<TemplateId>, TemplateError> {
        match fs::metadata(dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(TemplateError::Io {
                    path: dir.to_owned(),
                    source,
                });
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(TemplateError::Io {
                    path: dir.to_owned(),
                    source: io::Error::new(io::ErrorKind::NotADirectory, "not a directory"),
                });
            }
            Ok(_) => {}
        }
        let mut files = Vec::new();
        collect_files(dir, "", &mut files)?;
        files.sort();

        let mut staged = self.clone();
        let mut ids = Vec::with_capacity(files.len());
        for (id, path) in files {
            let source = fs::read_to_string(&path).map_err(|source| TemplateError::Io {
                path: path.clone(),
                source,
            })?;
            let id = TemplateId::new(id)?;
            staged.insert_id(id.clone(), source, TemplateOrigin::Override { path })?;
            ids.push(id);
        }
        *self = staged;
        Ok(ids)
    }

    /// Returns the template with this id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&RegisteredTemplate> {
        self.templates.get(id)
    }

    /// Returns the journal reference for the template with this id.
    #[must_use]
    pub fn template_ref(&self, id: &str) -> Option<TemplateRef> {
        self.get(id).map(RegisteredTemplate::template_ref)
    }

    /// Iterates over the registered ids in sorted order.
    pub fn ids(&self) -> impl Iterator<Item = &TemplateId> {
        self.templates.keys()
    }

    /// The number of registered templates.
    #[must_use]
    pub fn len(&self) -> usize {
        self.templates.len()
    }

    /// Whether the registry holds no templates.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    /// Renders the template `id` with `context`.
    ///
    /// The context is any serializable value, or a minijinja [`Value`] such
    /// as one built with [`minijinja::context!`]. The environment is the one
    /// [`new_environment`] builds, so an undefined variable is an error.
    ///
    /// # Errors
    ///
    /// Returns [`TemplateError::Unknown`] if no template has this id, and
    /// [`TemplateError::Render`] if rendering fails, for example on an
    /// undefined variable or an `include` of an unknown template.
    pub fn render<S: Serialize + ?Sized>(
        &self,
        id: &str,
        context: &S,
    ) -> Result<Rendered, TemplateError> {
        let root = self
            .get(id)
            .ok_or_else(|| TemplateError::Unknown(id.to_owned()))?
            .template_ref();

        // Templates load lazily, so the loader sees exactly the templates
        // this render uses, root first.
        let loaded = Arc::new(Mutex::new(Vec::<TemplateRef>::new()));
        let mut env = new_environment();
        let templates = Arc::clone(&self.templates);
        let record = Arc::clone(&loaded);
        env.set_loader(move |name| {
            let Some(template) = templates.get(name) else {
                return Ok(None);
            };
            let mut record = record.lock().unwrap_or_else(PoisonError::into_inner);
            if !record.iter().any(|seen| &seen.id == template.id()) {
                record.push(template.template_ref());
            }
            Ok(Some(template.source().to_owned()))
        });

        let render_error = |source| TemplateError::Render {
            id: id.to_owned(),
            source,
        };
        let text = env
            .get_template(id)
            .and_then(|template| template.render(Value::from(Serde(context))))
            .map_err(render_error)?;

        let mut loaded = loaded.lock().unwrap_or_else(PoisonError::into_inner);
        let dependencies = loaded
            .drain(..)
            .filter(|reference| reference.id != root.id)
            .collect();
        Ok(Rendered {
            text,
            template: root,
            dependencies,
        })
    }
}

/// Collects `(id, path)` for every regular file under `dir`, skipping hidden
/// entries. `prefix` is the id prefix for entries of `dir`.
fn collect_files(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), TemplateError> {
    let io_error = |path: &Path| {
        let path = path.to_owned();
        move |source| TemplateError::Io { path, source }
    };
    for entry in fs::read_dir(dir).map_err(io_error(dir))? {
        let entry = entry.map_err(io_error(dir))?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(TemplateError::Io {
                path,
                source: io::Error::new(io::ErrorKind::InvalidData, "file name is not UTF-8"),
            });
        };
        if name.starts_with('.') {
            continue;
        }
        let id = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let meta = fs::metadata(&path).map_err(io_error(&path))?;
        if meta.is_dir() {
            collect_files(&path, &id, out)?;
        } else if meta.is_file() {
            out.push((id, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::{ErrorKind, context};

    /// A scratch directory removed on drop.
    struct ScratchDir(tempfile::TempDir);

    impl ScratchDir {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("create scratch dir"))
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(&path, text).expect("write file");
            path
        }
    }

    fn defaults() -> TemplateRegistry {
        TemplateRegistry::from_embedded([
            ("greet.md", "Hello {{ name }}!\n"),
            (
                "system/base.md",
                "{% include 'system/rules.md' %}Model: {{ model }}\n",
            ),
            ("system/rules.md", "Be careful.\n"),
        ])
        .expect("defaults")
    }

    #[test]
    fn renders_text_and_ref() {
        let registry = defaults();
        let rendered = registry
            .render("greet.md", &context!(name => "Ada"))
            .expect("render");
        assert_eq!(rendered.text, "Hello Ada!\n");
        assert_eq!(rendered.template.id.as_str(), "greet.md");
        assert_eq!(
            rendered.template.digest,
            TemplateDigest::of("Hello {{ name }}!\n")
        );
        assert_eq!(rendered.dependencies, Vec::<TemplateRef>::new());
    }

    #[test]
    fn renders_serializable_context() {
        #[derive(Serialize)]
        struct Ctx<'a> {
            name: &'a str,
        }
        let rendered = defaults()
            .render("greet.md", &Ctx { name: "Grace" })
            .expect("render");
        assert_eq!(rendered.text, "Hello Grace!\n");
    }

    #[test]
    fn records_included_templates() {
        let registry = defaults();
        let rendered = registry
            .render("system/base.md", &context!(model => "m1"))
            .expect("render");
        assert_eq!(rendered.text, "Be careful.\nModel: m1\n");
        assert_eq!(
            rendered.dependencies,
            vec![registry.template_ref("system/rules.md").expect("rules")]
        );
        assert_eq!(rendered.dependencies[0].id.as_str(), "system/rules.md");
        let recorded = serde_json::to_string(&rendered.dependencies).unwrap();
        let loaded: Vec<TemplateRef> = serde_json::from_str(&recorded).unwrap();
        assert_eq!(loaded, rendered.dependencies);
    }

    #[test]
    fn repeated_includes_record_one_reference_in_first_load_order() {
        let registry = TemplateRegistry::from_embedded([
            ("root", "{% include 'z/outer' %}{% include 'a' %}"),
            ("z/outer", "outer {% include 'a' %}"),
            ("a", "inner"),
        ])
        .unwrap();
        let rendered = registry.render("root", &context!()).unwrap();
        assert_eq!(rendered.text, "outer innerinner");
        assert_eq!(
            rendered.dependencies,
            [
                registry.template_ref("z/outer").unwrap(),
                registry.template_ref("a").unwrap()
            ]
        );
    }

    #[test]
    fn undefined_variable_is_an_error() {
        let err = defaults()
            .render("greet.md", &context!())
            .expect_err("undefined");
        assert!(matches!(&err, TemplateError::Render { id, .. } if id == "greet.md"));
        assert_eq!(err.engine_kind(), Some(ErrorKind::UndefinedError));
    }

    #[test]
    fn unknown_template_is_an_error() {
        let err = defaults().render("nope", &context!()).expect_err("unknown");
        assert!(matches!(err, TemplateError::Unknown(id) if id == "nope"));

        let registry =
            TemplateRegistry::from_embedded([("a", "{% include 'missing' %}")]).expect("registry");
        let err = registry
            .render("a", &context!())
            .expect_err("missing include");
        assert_eq!(err.engine_kind(), Some(ErrorKind::TemplateNotFound));
    }

    #[test]
    fn syntax_errors_surface_at_insert() {
        let err = TemplateRegistry::from_embedded([("bad", "{% if %}")]).expect_err("syntax");
        assert!(matches!(&err, TemplateError::Syntax { id, .. } if id == "bad"));
        assert_eq!(err.engine_kind(), Some(ErrorKind::SyntaxError));
    }

    #[test]
    fn invalid_ids_are_rejected() {
        let err = TemplateRegistry::from_embedded([("../x", "x")]).expect_err("invalid");
        assert!(matches!(err, TemplateError::InvalidId { .. }));
    }

    #[test]
    fn digest_changes_when_text_changes() {
        let mut registry = defaults();
        let before = registry.template_ref("greet.md").expect("greet");
        let replaced = registry
            .insert("greet.md", "Hi {{ name }}!\n", TemplateOrigin::Embedded)
            .expect("insert")
            .expect("replaced");
        assert_eq!(replaced.template_ref(), before);
        let after = registry.template_ref("greet.md").expect("greet");
        assert_eq!(after.id, before.id);
        assert_ne!(after.digest, before.digest);
        let rendered = registry
            .render("greet.md", &context!(name => "Ada"))
            .expect("render");
        assert_eq!(rendered.template, after);
    }

    #[test]
    fn overrides_replace_and_add() {
        let dir = ScratchDir::new();
        let rules = dir.write("system/rules.md", "Be bold.\n");
        dir.write("extra.md", "Extra {{ x }}\n");
        dir.write(".hidden", "ignored");
        dir.write(".git/config", "ignored");

        let mut registry = defaults();
        let original = registry.template_ref("system/rules.md").expect("rules");
        let ids = registry.load_overrides(dir.path()).expect("load");
        assert_eq!(
            ids.iter().map(TemplateId::as_str).collect::<Vec<_>>(),
            ["extra.md", "system/rules.md"]
        );
        assert_eq!(registry.len(), 4);

        let rules_template = registry.get("system/rules.md").expect("rules");
        assert_eq!(rules_template.id(), &ids[1]);
        assert!(registry.ids().any(|id| id == &ids[0]));
        assert_eq!(
            rules_template.origin(),
            &TemplateOrigin::Override { path: rules }
        );
        assert_ne!(rules_template.digest(), original.digest);
        assert_eq!(
            registry.get("greet.md").expect("greet").origin(),
            &TemplateOrigin::Embedded
        );

        let rendered = registry
            .render("system/base.md", &context!(model => "m2"))
            .expect("render");
        assert_eq!(rendered.text, "Be bold.\nModel: m2\n");
        assert_eq!(rendered.dependencies, [rules_template.template_ref()]);
        assert_eq!(
            rendered.dependencies[0].digest,
            TemplateDigest::of("Be bold.\n")
        );
        assert_eq!(
            registry
                .render("extra.md", &context!(x => 1))
                .expect("render")
                .text,
            "Extra 1\n"
        );
    }

    #[test]
    fn missing_override_dir_loads_nothing() {
        let dir = ScratchDir::new();
        let mut registry = defaults();
        let ids = registry
            .load_overrides(&dir.path().join("does-not-exist"))
            .expect("load");
        assert_eq!(ids, Vec::<TemplateId>::new());
        assert_eq!(registry.len(), 3);
    }

    #[test]
    fn failed_override_load_changes_nothing() {
        let dir = ScratchDir::new();
        dir.write("a.md", "fine");
        dir.write("b.md", "{% for %}");
        let mut registry = defaults();
        let err = registry.load_overrides(dir.path()).expect_err("syntax");
        assert!(matches!(&err, TemplateError::Syntax { id, .. } if id == "b.md"));
        assert!(registry.get("a.md").is_none());
        assert_eq!(registry.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_in_an_override_filename_rejects_the_whole_batch() {
        let dir = ScratchDir::new();
        dir.write("a.md", "fine");
        dir.write("b\\rules.md", "invalid id");
        let mut registry = defaults();
        let err = registry.load_overrides(dir.path()).unwrap_err();
        assert!(matches!(err, TemplateError::InvalidId { id, .. } if id == "b\\rules.md"));
        assert!(registry.get("a.md").is_none());
        assert_eq!(registry.len(), 3);
    }

    #[test]
    fn override_path_that_is_a_file_is_an_error() {
        let dir = ScratchDir::new();
        let file = dir.write("file", "x");
        let err = defaults().load_overrides(&file).expect_err("not a dir");
        assert!(matches!(err, TemplateError::Io { .. }));
    }

    #[test]
    fn clones_are_independent() {
        let original = defaults();
        let mut copy = original.clone();
        copy.insert("greet.md", "Yo\n", TemplateOrigin::Embedded)
            .expect("insert");
        assert_eq!(
            original
                .render("greet.md", &context!(name => "A"))
                .expect("render")
                .text,
            "Hello A!\n"
        );
        assert_eq!(
            copy.render("greet.md", &context!()).expect("render").text,
            "Yo\n"
        );
    }
}
