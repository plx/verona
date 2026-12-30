//! The tool registry: namespacing by source, duplicate detection, and a
//! deterministic order.
//!
//! Owned by #61: Tool trait, registry, metadata, and result model.
//!
//! Each tool is registered with the [`ToolOrigin`] it came from. The origin
//! decides the namespace in front of the tool's own name:
//!
//! | Origin | Qualified name |
//! | --- | --- |
//! | [`ToolOrigin::Builtin`] | `read` |
//! | [`ToolOrigin::Extension`] | `{namespace}__{name}` |
//! | [`ToolOrigin::Mcp`] | `mcp__{server}__{name}` |
//!
//! Qualified names are unique. Registering a second tool under a name already
//! taken fails with [`RegistryError::Duplicate`], which names both origins.
//!
//! Iteration order does not depend on registration order: built-in tools
//! come first, then extension namespaces, then MCP servers, each sorted by
//! namespace and then by tool name. The built-in prefix of the tool list
//! therefore stays stable as servers come and go, which keeps provider
//! prompt caches warm.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_types::{ToolName, ToolNamespace, escape::Escaped};

use crate::context::ToolContext;
use crate::meta::{FileAccess, ToolMeta};
use crate::result::{ToolError, ToolResult};
use crate::source::{Mounted, SourceTrust};
use crate::tool::{
    FamilyDefault, FamilyError, ModeTool, NativeMode, NativeTool, Tool, ToolDefinition, ToolFamily,
};

/// The longest qualified name the registry accepts. It is the Anthropic
/// Messages API limit; adapters for providers with a lower limit shorten
/// names when they lower a request.
pub const MAX_NAME_BYTES: usize = 128;

/// Where a tool came from. It decides the tool's namespace and its place in
/// the registry's order.
///
/// The derived ordering is the registry's order: variants in declaration
/// order, then by namespace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolOrigin {
    /// Shipped with Verona. Built-in tools keep their bare names.
    Builtin,
    /// From a plugin, skill, script, or client, under its own namespace.
    Extension {
        /// The namespace, such as a plugin's name.
        namespace: ToolNamespace,
    },
    /// From an MCP server.
    Mcp {
        /// The server's name.
        server: ToolNamespace,
    },
}

impl ToolOrigin {
    /// The origin for an MCP server.
    #[must_use]
    pub const fn mcp(server: ToolNamespace) -> Self {
        Self::Mcp { server }
    }

    /// The origin for an extension namespace.
    #[must_use]
    pub const fn extension(namespace: ToolNamespace) -> Self {
        Self::Extension { namespace }
    }

    /// The prefix this origin puts in front of a tool name, including the
    /// trailing separator. Empty for built-in tools.
    #[must_use]
    pub fn prefix(&self) -> String {
        match self {
            Self::Builtin => String::new(),
            Self::Extension { namespace } => namespace.extension_prefix(),
            Self::Mcp { server } => server.mcp_prefix(),
        }
    }

    /// The name the model sees for a tool with this local name.
    #[must_use]
    pub fn qualify(&self, name: &str) -> ToolName {
        ToolName::new(format!("{}{name}", self.prefix()))
    }
}

impl fmt::Display for ToolOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => f.write_str("built-in tools"),
            Self::Extension { namespace } => write!(f, "extension `{namespace}`"),
            Self::Mcp { server } => write!(f, "MCP server `{server}`"),
        }
    }
}

/// Why the registry refused a tool.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// The family has no valid, unambiguous static binding.
    #[error(transparent)]
    Family(#[from] FamilyError),
    /// Another tool already has this qualified name.
    #[error("tool `{name}` from {new} collides with the tool of the same name from {existing}")]
    Duplicate {
        /// The qualified name both tools would have.
        name: ToolName,
        /// The origin of the tool already registered.
        existing: ToolOrigin,
        /// The origin of the tool that was refused.
        new: ToolOrigin,
    },
    /// The local or qualified tool name is not usable.
    #[error("invalid tool name `{}`: {reason}", Escaped::line(name))]
    InvalidName {
        /// The name that was refused.
        name: String,
        /// What is wrong with it.
        reason: String,
    },
}

/// A tool in the registry, with its origin and its definition snapshot.
#[derive(Clone)]
pub struct RegisteredTool {
    origin: ToolOrigin,
    pub(crate) source_trust: Option<SourceTrust>,
    local_name: String,
    definition: ToolDefinition,
    native: Option<Arc<NativeMode>>,
    tool: Arc<dyn Tool>,
}

impl RegisteredTool {
    /// The qualified name the model calls the tool by.
    #[must_use]
    pub fn name(&self) -> &str {
        self.definition.name.as_str()
    }

    /// The tool's name within its origin.
    #[must_use]
    pub fn local_name(&self) -> &str {
        &self.local_name
    }

    /// Where the tool came from.
    #[must_use]
    pub const fn origin(&self) -> &ToolOrigin {
        &self.origin
    }

    /// Host-assigned trust for an attached source. Individually registered
    /// implementations are supplied directly by the host.
    #[must_use]
    pub const fn trust(&self) -> SourceTrust {
        if self.native.is_some() && !matches!(self.origin, ToolOrigin::Builtin) {
            return SourceTrust::Untrusted;
        }
        match self.source_trust {
            Some(trust) => trust,
            None => SourceTrust::Trusted,
        }
    }

    /// The definition snapshot taken at registration, under the qualified
    /// name.
    #[must_use]
    pub const fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    /// The tool's behavior hints, as snapshotted.
    #[must_use]
    pub const fn meta(&self) -> &ToolMeta {
        &self.definition.meta
    }

    /// Only the host's built-ins can claim the file handling that allows
    /// edits in `accept_edits` and interprets structured patch results.
    #[must_use]
    pub fn builtin_files(&self) -> Option<FileAccess> {
        match self.origin {
            ToolOrigin::Builtin => self.meta().files,
            ToolOrigin::Mcp { .. } | ToolOrigin::Extension { .. } => None,
        }
    }

    /// The pre-#766 definition used by script bindings and old deferred
    /// catalogs. The scheduler used to derive these facts by name. They
    /// do not change the callable contract. Keep all other fields intact.
    #[must_use]
    pub fn legacy_definition(&self) -> Cow<'_, ToolDefinition> {
        let mut definition = Cow::Borrowed(self.definition());
        if self.builtin_files().is_some() {
            definition.to_mut().meta.files = None;
        }
        definition
    }

    /// A checked static signature for native calls, independent of provider names.
    #[must_use]
    pub fn native_mode(&self) -> Option<&NativeMode> {
        self.native.as_deref()
    }

    /// The tool itself.
    #[must_use]
    pub fn tool(&self) -> &Arc<dyn Tool> {
        &self.tool
    }
}

impl fmt::Debug for RegisteredTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredTool")
            .field("origin", &self.origin)
            .field("local_name", &self.local_name)
            .field("definition", &self.definition)
            .finish_non_exhaustive()
    }
}

type SortKey = (ToolOrigin, String);

/// The set of tools available to a session.
///
/// See the [module documentation](self) for namespacing and order.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    pub(crate) sources: BTreeMap<ToolOrigin, Mounted>,
    tools: BTreeMap<SortKey, RegisteredTool>,
    by_name: HashMap<ToolName, SortKey>,
}

impl ToolRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tool from an origin and returns its qualified name.
    ///
    /// The tool's definition is snapshotted now, under the qualified name.
    ///
    /// # Errors
    ///
    /// [`RegistryError::InvalidName`] if the local or qualified name
    /// is not usable, and [`RegistryError::Duplicate`] if the
    /// qualified name is already taken. A refused tool leaves the registry
    /// unchanged.
    pub fn register(
        &mut self,
        origin: ToolOrigin,
        tool: Arc<dyn Tool>,
    ) -> Result<ToolName, RegistryError> {
        self.insert(origin, tool, None)
    }

    pub(crate) fn insert(
        &mut self,
        origin: ToolOrigin,
        tool: Arc<dyn Tool>,
        source_trust: Option<SourceTrust>,
    ) -> Result<ToolName, RegistryError> {
        self.insert_entry(origin, tool, source_trust, None)
    }

    fn insert_entry(
        &mut self,
        origin: ToolOrigin,
        tool: Arc<dyn Tool>,
        source_trust: Option<SourceTrust>,
        native: Option<Arc<NativeMode>>,
    ) -> Result<ToolName, RegistryError> {
        let local_name = tool.name().to_owned();
        // Only the static binder can generate a logical dotted signature.
        // External listings and ordinary tools keep the local name grammar.
        if native.is_none() {
            validate_local_name(&local_name)?;
        }
        let name = origin.qualify(&local_name);
        if name.as_str().len() > MAX_NAME_BYTES {
            return Err(RegistryError::InvalidName {
                name: name.into(),
                reason: format!("qualified names are at most {MAX_NAME_BYTES} bytes"),
            });
        }
        if let Some((existing, _)) = self.by_name.get(&name) {
            return Err(RegistryError::Duplicate {
                name,
                existing: existing.clone(),
                new: origin,
            });
        }

        let mut definition = tool.definition();
        definition.name.clone_from(&name);
        let key = (origin.clone(), local_name.clone());
        self.by_name.insert(name.clone(), key.clone());
        self.tools.insert(
            key,
            RegisteredTool {
                origin,
                source_trust,
                local_name,
                definition,
                native,
                tool,
            },
        );
        Ok(name)
    }

    /// Removes the tool with this qualified name and returns it.
    pub fn unregister(&mut self, name: &str) -> Option<RegisteredTool> {
        let key = self.by_name.remove(name)?;
        self.tools.remove(&key)
    }

    pub(crate) fn clear_source_tools(&mut self, origin: &ToolOrigin) {
        self.tools.retain(|(o, _), entry| {
            let remove = o == origin && entry.source_trust.is_some();
            if remove {
                self.by_name.remove(entry.name());
            }
            !remove
        });
    }

    /// Publish every signature together. Only a trusted, independently
    /// registered built-in can supply the policy of a preserved default.
    /// Names are generated from declared parts, never split from source text.
    ///
    /// # Errors
    ///
    /// A failed family check or any collision leaves the registry unchanged.
    pub fn register_family(
        &mut self,
        origin: ToolOrigin,
        family: ToolFamily,
        default: FamilyDefault,
        implementation: Arc<dyn NativeTool>,
    ) -> Result<Vec<ToolName>, RegistryError> {
        // A second declaration cannot add disjoint signatures to the same
        // family under a different implementation or revision.
        if self.iter().any(|tool| {
            tool.origin() == &origin
                && tool
                    .native_mode()
                    .is_some_and(|mode| mode.alias() == &family.alias)
        }) {
            return Err(FamilyError::Duplicate.into());
        }
        let modes = family.bind(&origin)?;
        let (meta, preserved) = match (&origin, default) {
            (ToolOrigin::Builtin, FamilyDefault::KeepBuiltin) => {
                let bare = modes
                    .iter()
                    .find(|mode| mode.is_default())
                    .ok_or(FamilyError::Default)?;
                let existing = self
                    .get(bare.qualified().as_str())
                    .filter(|entry| {
                        entry.origin() == &ToolOrigin::Builtin
                            && entry.source_trust.is_none()
                            && entry.native_mode().is_none()
                            && &entry.definition().input_schema == bare.input().canonical()
                    })
                    .ok_or(FamilyError::Existing)?;
                (*existing.meta(), Some(Arc::clone(existing.tool())))
            }
            (ToolOrigin::Builtin, FamilyDefault::Register) => (implementation.meta(), None),
            (ToolOrigin::Extension { .. }, FamilyDefault::Register) => {
                (ToolMeta::conservative(), None)
            }
            (ToolOrigin::Extension { .. }, FamilyDefault::KeepBuiltin)
            | (ToolOrigin::Mcp { .. }, _) => {
                return Err(FamilyError::Origin.into());
            }
        };
        let mut staged = Self::new();
        let mut added = Vec::new();
        let bindings = std::iter::repeat_n((origin, implementation, preserved), modes.len());
        for (mode, (origin, implementation, preserved)) in modes.into_iter().zip(bindings) {
            if default == FamilyDefault::KeepBuiltin && mode.is_default() {
                continue;
            }
            let mode = Arc::new(mode);
            let tool = ModeTool {
                mode: Arc::clone(&mode),
                implementation,
                meta,
                preserved,
            };
            added.push(staged.insert_entry(origin, Arc::new(tool), None, Some(mode))?);
        }
        self.publish(staged, None)?;
        Ok(added)
    }

    pub(crate) fn install_snapshot(
        &mut self,
        origin: &ToolOrigin,
        staged: Self,
    ) -> Result<(), RegistryError> {
        self.publish(staged, Some(origin))
    }

    fn publish(
        &mut self,
        mut staged: Self,
        replace: Option<&ToolOrigin>,
    ) -> Result<(), RegistryError> {
        for candidate in staged.iter() {
            if let Some(existing) = self.get(candidate.name())
                && (Some(existing.origin()) != replace || existing.source_trust.is_none())
            {
                return Err(RegistryError::Duplicate {
                    name: candidate.definition().name.clone(),
                    existing: existing.origin().clone(),
                    new: candidate.origin().clone(),
                });
            }
        }
        if let Some(origin) = replace {
            self.clear_source_tools(origin);
        }
        self.tools.append(&mut staged.tools);
        self.by_name.extend(staged.by_name);
        Ok(())
    }

    /// The tool with this qualified name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&RegisteredTool> {
        self.by_name.get(name).and_then(|key| self.tools.get(key))
    }

    /// Whether a tool has this qualified name.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// The number of tools.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Whether the registry has no tools.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// The tools, in the registry's deterministic order.
    pub fn iter(&self) -> impl Iterator<Item = &RegisteredTool> {
        self.tools.values()
    }

    /// Entries that a tool source or script stub can represent without
    /// the captured mode and its result contract. Preserve registry order.
    pub fn iter_without_modes(&self) -> impl Iterator<Item = &RegisteredTool> {
        self.iter().filter(|entry| entry.native_mode().is_none())
    }

    /// The qualified names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.iter().map(RegisteredTool::name)
    }

    /// The definition snapshots, in order.
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.iter().map(|t| t.definition.clone()).collect()
    }

    /// Calls the tool with this qualified name and always returns a result
    /// for the model.
    ///
    /// An unknown name, a cancelled context, and every [`ToolError`] lower
    /// to an error result. This does not check `args`: the caller validates
    /// them with [`crate::validate`] first. The `verona-core` scheduler does
    /// so for model tool calls before it authorizes them.
    #[expect(
        clippy::same_name_method,
        reason = "this call lowers every error into a result for the model; the ToolSource impl returns the typed error from try_call, as every source does"
    )]
    pub async fn call(&self, name: &str, ctx: &ToolContext, args: Value) -> ToolResult {
        self.try_call(name, ctx, args)
            .await
            .unwrap_or_else(ToolError::into_result)
    }

    /// Calls a tool while preserving its typed error for journal attribution.
    ///
    /// # Errors
    ///
    /// If the tool is missing, its context is cancelled, or its implementation fails.
    pub async fn try_call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let entry = self
            .get(name)
            .ok_or_else(|| ToolError::failed(format!("No tool named `{name}` is available.")))?;
        ctx.check_cancelled()?;
        let (call, _progress) = ctx.for_call();
        let result = entry.tool.call(&call, args).await?;
        Ok(result.after_call(entry.native_mode()))
    }
}

impl fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("tools", &self.names().collect::<Vec<_>>())
            .finish()
    }
}

fn invalid(name: &str, reason: &str) -> RegistryError {
    RegistryError::InvalidName {
        name: name.to_owned(),
        reason: reason.to_owned(),
    }
}

fn validate_local_name(name: &str) -> Result<(), RegistryError> {
    if name.is_empty() {
        return Err(invalid(name, "a tool name cannot be empty"));
    }
    if !ToolName::valid_local_name(name) {
        return Err(invalid(
            name,
            "a tool name may contain only ASCII letters, digits, `_` and `-`",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::context::test_operation_id;
    use crate::context::tests::block_on;
    use crate::result::ToolContent;

    /// A tool that returns a fixed outcome.
    struct Fixed {
        name: String,
        outcome: Result<ToolResult, ToolError>,
    }

    impl Fixed {
        fn ok(name: &str) -> Arc<dyn Tool> {
            Arc::new(Self {
                name: name.to_owned(),
                outcome: Ok(ToolResult::text(format!("{name} ran"))),
            })
        }

        fn failing(name: &str, error: ToolError) -> Arc<dyn Tool> {
            Arc::new(Self {
                name: name.to_owned(),
                outcome: Err(error),
            })
        }
    }

    #[async_trait]
    impl Tool for Fixed {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &'static str {
            "A test tool."
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn meta(&self) -> ToolMeta {
            ToolMeta::read_only()
        }

        async fn call(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolResult, ToolError> {
            self.outcome.clone()
        }
    }

    fn registrations() -> Vec<(ToolOrigin, &'static str)> {
        vec![
            (ToolOrigin::mcp("zeta".parse().unwrap()), "alpha"),
            (ToolOrigin::Builtin, "write"),
            (ToolOrigin::mcp("github".parse().unwrap()), "search"),
            (ToolOrigin::extension("plugin".parse().unwrap()), "lint"),
            (ToolOrigin::Builtin, "read"),
            (ToolOrigin::mcp("github".parse().unwrap()), "issues"),
            (ToolOrigin::Builtin, "bash"),
        ]
    }

    fn registry_from(order: &[(ToolOrigin, &str)]) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for (origin, name) in order {
            registry
                .register(origin.clone(), Fixed::ok(name))
                .expect("registers");
        }
        registry
    }

    #[test]
    fn order_is_deterministic_and_puts_builtins_first() {
        let forward = registrations();
        let mut backward = registrations();
        backward.reverse();

        let a = registry_from(&forward);
        let b = registry_from(&backward);
        let expected = [
            "bash",
            "read",
            "write",
            "plugin__lint",
            "mcp__github__issues",
            "mcp__github__search",
            "mcp__zeta__alpha",
        ];
        assert_eq!(a.names().collect::<Vec<_>>(), expected);
        assert_eq!(b.names().collect::<Vec<_>>(), expected);
        assert_eq!(
            serde_json::to_string(&a.definitions()).expect("serializes"),
            serde_json::to_string(&b.definitions()).expect("serializes"),
        );
    }

    #[test]
    fn same_tool_name_coexists_under_different_namespaces() {
        let mut registry = ToolRegistry::new();
        let names = [
            ToolOrigin::Builtin,
            ToolOrigin::mcp("one".parse().unwrap()),
            ToolOrigin::mcp("two".parse().unwrap()),
            ToolOrigin::extension("ext".parse().unwrap()),
        ]
        .into_iter()
        .map(|origin| {
            registry
                .register(origin, Fixed::ok("search"))
                .expect("registers")
        })
        .collect::<Vec<_>>();
        assert_eq!(
            names.iter().map(ToolName::as_str).collect::<Vec<_>>(),
            [
                "search",
                "mcp__one__search",
                "mcp__two__search",
                "ext__search"
            ]
        );
        assert_eq!(registry.len(), 4);
        let entry = registry.get("mcp__two__search").expect("present");
        assert_eq!(entry.local_name(), "search");
        assert_eq!(entry.origin(), &ToolOrigin::mcp("two".parse().unwrap()));
        assert_eq!(entry.definition().name.as_str(), "mcp__two__search");
    }

    #[test]
    fn namespace_collision_is_refused_and_names_both_origins() {
        let mut registry = ToolRegistry::new();
        registry
            .register(
                ToolOrigin::mcp("github".parse().unwrap()),
                Fixed::ok("search"),
            )
            .expect("registers");

        let error = registry
            .register(ToolOrigin::Builtin, Fixed::ok("mcp__github__search"))
            .expect_err("collides");
        assert_eq!(
            error,
            RegistryError::Duplicate {
                name: "mcp__github__search".into(),
                existing: ToolOrigin::mcp("github".parse().unwrap()),
                new: ToolOrigin::Builtin,
            }
        );
        assert_eq!(
            error.to_string(),
            "tool `mcp__github__search` from built-in tools collides with the tool of the \
             same name from MCP server `github`"
        );

        let error = registry
            .register(
                ToolOrigin::extension("mcp".parse().unwrap()),
                Fixed::ok("github__search"),
            )
            .expect_err("collides");
        assert!(matches!(error, RegistryError::Duplicate { .. }), "{error}");

        assert_eq!(registry.len(), 1);
        assert_eq!(
            registry
                .get("mcp__github__search")
                .map(RegisteredTool::origin),
            Some(&ToolOrigin::mcp("github".parse().unwrap()))
        );
    }

    #[test]
    fn registering_the_same_tool_twice_is_refused() {
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolOrigin::Builtin, Fixed::ok("read"))
            .expect("registers");
        let error = registry
            .register(ToolOrigin::Builtin, Fixed::ok("read"))
            .expect_err("duplicate");
        assert!(matches!(error, RegistryError::Duplicate { name, .. } if name.as_str() == "read"));
    }

    #[test]
    fn qualification_round_trips_through_the_shared_grammar() {
        use verona_types::{BuiltinTool, ToolNameParts};
        let namespace = ToolNamespace::new("team-tools").unwrap();
        let local = "read__notes";
        let cases = [
            (
                ToolOrigin::Builtin,
                "read",
                ToolNameParts::Builtin(BuiltinTool::Read),
            ),
            (
                ToolOrigin::extension(namespace.clone()),
                local,
                ToolNameParts::Extension {
                    namespace: namespace.clone(),
                    local,
                },
            ),
            (
                ToolOrigin::mcp(namespace.clone()),
                local,
                ToolNameParts::Mcp {
                    server: namespace,
                    local,
                },
            ),
        ];
        for (origin, name, parts) in cases {
            let qualified = origin.qualify(name);
            assert_eq!(qualified.as_str(), format!("{}{name}", origin.prefix()));
            assert_eq!(qualified.parts(), parts);
        }
    }

    #[test]
    fn origins_keep_their_wire_shape_and_reject_invalid_namespaces() {
        for json in [
            r#"{"kind":"builtin"}"#,
            r#"{"kind":"extension","namespace":"notes"}"#,
            r#"{"kind":"mcp","server":"my-server"}"#,
        ] {
            let origin: ToolOrigin = serde_json::from_str(json).unwrap();
            assert_eq!(serde_json::to_string(&origin).unwrap(), json);
        }
        for json in [
            r#"{"kind":"mcp","server":"my.server"}"#,
            r#"{"kind":"extension","namespace":"bad__name"}"#,
        ] {
            assert!(serde_json::from_str::<ToolOrigin>(json).is_err());
        }
    }

    #[test]
    fn invalid_names_are_refused() {
        let long = "x".repeat(MAX_NAME_BYTES);
        let cases = [
            (ToolOrigin::Builtin, ""),
            (ToolOrigin::Builtin, "read file"),
            (ToolOrigin::Builtin, "read.file"),
            (ToolOrigin::mcp("server".parse().unwrap()), long.as_str()),
        ];
        let mut registry = ToolRegistry::new();
        for (origin, name) in cases {
            let error = registry
                .register(origin.clone(), Fixed::ok(name))
                .expect_err("invalid");
            assert!(
                matches!(error, RegistryError::InvalidName { .. }),
                "{origin:?} {name}: {error}"
            );
        }
        assert!(registry.is_empty());
        let error = registry
            .register(ToolOrigin::Builtin, Fixed::ok("a\nb\u{1b}"))
            .expect_err("invalid");
        assert!(
            error
                .to_string()
                .starts_with(r"invalid tool name `a\nb\u001B`: "),
            "{error}"
        );
        registry
            .register(ToolOrigin::Builtin, Fixed::ok(&long))
            .expect("a bare name may use the full length");
    }

    #[test]
    fn unregister_frees_names_and_detach_keeps_host_registrations() {
        let mut registry = registry_from(&registrations());
        assert!(registry.unregister("read").is_some());
        assert!(registry.unregister("read").is_none());
        assert!(!registry.contains("read"));

        // The host registered these tools itself, so they belong to no
        // attached source and detaching the origin leaves them in place.
        let github = ToolOrigin::mcp("github".parse().unwrap());
        assert!(!registry.detach_source(&github));
        assert_eq!(
            registry.names().collect::<Vec<_>>(),
            [
                "bash",
                "write",
                "plugin__lint",
                "mcp__github__issues",
                "mcp__github__search",
                "mcp__zeta__alpha"
            ]
        );
        assert!(registry.unregister("mcp__github__search").is_some());
        registry
            .register(github, Fixed::ok("search"))
            .expect("the name is free again");
    }

    #[test]
    fn call_dispatches_and_lowers_errors() {
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolOrigin::Builtin, Fixed::ok("read"))
            .expect("registers");
        registry
            .register(
                ToolOrigin::mcp("slow".parse().unwrap()),
                Fixed::failing("wait", ToolError::timeout(Duration::from_secs(5))),
            )
            .expect("registers");
        let ctx = ToolContext::new(test_operation_id(1));

        let ok = block_on(registry.call("read", &ctx, json!({})));
        assert_eq!(ok, ToolResult::text("read ran"));

        let timed_out = block_on(registry.call("mcp__slow__wait", &ctx, json!({})));
        assert!(timed_out.is_error);
        assert_eq!(
            timed_out.content,
            vec![ToolContent::text("The tool call timed out after 5s.")]
        );

        let unknown = block_on(registry.call("wait", &ctx, json!({})));
        assert!(unknown.is_error);
        assert_eq!(unknown.joined_text(), "No tool named `wait` is available.");
    }

    #[test]
    fn call_with_a_cancelled_context_does_not_run_the_tool() {
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolOrigin::Builtin, Fixed::ok("read"))
            .expect("registers");
        let token = CancellationToken::new();
        token.cancel();
        let ctx = ToolContext::new(test_operation_id(1)).with_cancellation(token);
        let result = block_on(registry.call("read", &ctx, json!({})));
        assert_eq!(result, ToolError::Cancelled.into_result());
    }

    #[test]
    fn call_future_is_send() {
        fn assert_send<T: Send>(_: &T) {}
        let registry = ToolRegistry::new();
        let ctx = ToolContext::new(test_operation_id(1));
        let future = registry.call("read", &ctx, Value::Null);
        assert_send(&future);
        assert_eq!(
            block_on(future).joined_text(),
            "No tool named `read` is available."
        );
    }

    #[test]
    fn definitions_are_snapshots_under_qualified_names() {
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolOrigin::mcp("fs".parse().unwrap()), Fixed::ok("read"))
            .expect("registers");
        let definitions = registry.definitions();
        assert_eq!(
            serde_json::to_value(&definitions).expect("serializes"),
            json!([{
                "name": "mcp__fs__read",
                "description": "A test tool.",
                "input_schema": {"type": "object"},
                "meta": {
                    "read_only": true,
                    "destructive": false,
                    "idempotent": true,
                    "open_world": false,
                    "concurrency": "read",
                },
            }])
        );
    }

    #[test]
    fn origin_serde_and_display() {
        assert_eq!(
            serde_json::to_value(ToolOrigin::mcp("github".parse().unwrap())).expect("serializes"),
            json!({"kind": "mcp", "server": "github"})
        );
        assert_eq!(
            serde_json::to_value(ToolOrigin::Builtin).expect("serializes"),
            json!({"kind": "builtin"})
        );
        assert_eq!(
            ToolOrigin::extension("p".parse().unwrap()).to_string(),
            "extension `p`"
        );
    }
}
