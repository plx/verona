//! R10 (#790): the public functions of a library crate return typed errors.
//!
//! `R10.result`: in production code, no plain `pub` function or method, and
//! no method of a `pub` trait, returns a `Result` whose error is a string. A
//! caller cannot match on such an error, and it has no `source()`. A string
//! is `String`, `&str`, or a `str` in a `Box`, `Arc`, `Rc` or `Cow`.
//!
//! - The `Result` can be anywhere in the return type, such as in the `Output`
//!   of a boxed future.
//! - A type alias is followed to what it stands for, through its type
//!   parameters and further aliases. The rule finds the alias in the file, in
//!   the crate, or in the workspace crate that a `use` or a path names.
//! - `type Err = String;` or `type Error = &'static str;` in the
//!   implementation of a trait for a `pub` type of the crate is a finding too,
//!   because the trait's public methods, such as `from_str`, return it.
//!
//! The subject is the file, and the key is the function's or associated
//! type's item-scoped name, such as `trait PromptClient::fn get`.
//!
//! # Limits
//!
//! The rule does not look at `verona-cli`, which is not a library, or at an
//! error that is another type without a cause, such as `Vec<String>`.
//! `deny.toml` keeps `anyhow` out of the library crates. The rule does not
//! see a function or an alias that a macro generates, an alias that a glob
//! `use` brings in from another crate, or an associated type with another
//! name. It does not follow a `pub use`, so it does not see an alias that is
//! re-exported from another crate or under a new name. It matches names, so
//! two aliases of one name in one crate are both tried unless one of them is
//! in the file.

use std::collections::{BTreeMap, BTreeSet};

use crate::rules::Finding;
use crate::scan::returns::{Alias, Returned, Written};
use crate::scan::{Facts, Kind, Source};

/// The only crate that is not a library.
const BINARY: &str = "verona-cli";

/// How many aliases one name may lead through. It only stops two aliases that
/// share names from leading to each other for ever.
const MAX_ALIASES: usize = 8;

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    let names = Names::new(facts);
    let library = facts.signatures.returned.iter().filter(|r| {
        r.krate != BINARY
            && r.error_of
                .as_ref()
                .is_none_or(|ty| names.public.contains(&(r.krate.as_str(), ty.as_str())))
    });
    for returned in library {
        let from = Source {
            krate: &returned.krate,
            path: &returned.path,
        };
        let is_string = if returned.error_of.is_some() {
            names.is_string(&returned.ty, from, MAX_ALIASES)
        } else {
            names.has_string_error(&returned.ty, from, MAX_ALIASES)
        };
        if is_string {
            out.push(finding(returned));
        }
    }
}

fn finding(returned: &Returned) -> Finding {
    let message = if returned.error_of.is_some() {
        format!(
            "`{}` is a string, and the trait's public methods return it as their error",
            returned.key
        )
    } else {
        format!(
            "the public `{}` returns a `Result` whose error is a string",
            returned.key
        )
    };
    Finding {
        rule: "R10.result",
        path: returned.path.clone(),
        line: returned.line,
        test: false,
        subject: returned.path.clone(),
        key: returned.key.clone(),
        message,
        hint: "return a thiserror type that a caller can match on and that keeps the cause"
            .to_owned(),
        allowed: None,
    }
}

/// What the names in the workspace's signatures stand for.
struct Names<'a> {
    aliases: BTreeMap<&'a str, Vec<&'a Alias>>,
    /// The path that a file's `use` gives a name.
    imports: BTreeMap<(&'a str, &'a str), &'a str>,
    /// Each workspace crate's name in a path, and its package name.
    crates: BTreeMap<String, &'a str>,
    /// The crate and name of each `pub` type.
    public: BTreeSet<(&'a str, &'a str)>,
    /// The file and name of each type that is not an alias.
    defined: BTreeSet<(&'a str, &'a str)>,
}

impl<'a> Names<'a> {
    fn new(facts: &'a Facts) -> Self {
        let mut aliases: BTreeMap<&str, Vec<&Alias>> = BTreeMap::new();
        for alias in &facts.signatures.aliases {
            aliases.entry(&alias.name).or_default().push(alias);
        }
        let imports = &facts.signatures.imports;
        let types = || facts.defs.iter().filter(|d| !d.test && d.kind.is_type());
        Self {
            crates: aliases
                .values()
                .flatten()
                .map(|a| (a.krate.replace('-', "_"), a.krate.as_str()))
                .collect(),
            aliases,
            imports: imports
                .iter()
                .map(|i| ((i.path.as_str(), i.name.as_str()), i.target.as_str()))
                .collect(),
            public: types()
                .filter(|d| d.public)
                .map(|d| (d.krate.as_str(), d.name.as_str()))
                .collect(),
            defined: types()
                .filter(|d| d.kind != Kind::TypeAlias)
                .map(|d| (d.path.as_str(), d.name.as_str()))
                .collect(),
        }
    }

    /// Whether a `Result` anywhere in `ty` has a string as its error.
    fn has_string_error(&self, ty: &Written, from: Source<'_>, aliases_left: usize) -> bool {
        let meant = self.expand(ty, from, aliases_left);
        if !meant.is_empty() {
            return meant
                .iter()
                .any(|(ty, from)| self.has_string_error(ty, *from, aliases_left - 1));
        }
        let error = match ty.args.as_slice() {
            [_, error] if leaf(&ty.name) == "Result" => Some(error),
            _ => None,
        };
        error.is_some_and(|error| self.is_string(error, from, aliases_left))
            || ty
                .args
                .iter()
                .any(|arg| self.has_string_error(arg, from, aliases_left))
    }

    /// Whether `ty` is a string, owned or borrowed.
    fn is_string(&self, ty: &Written, from: Source<'_>, aliases_left: usize) -> bool {
        let meant = self.expand(ty, from, aliases_left);
        if !meant.is_empty() {
            return meant
                .iter()
                .any(|(ty, from)| self.is_string(ty, *from, aliases_left - 1));
        }
        match (leaf(&ty.name), ty.args.as_slice()) {
            ("String" | "str", []) => true,
            ("&" | "Box" | "Arc" | "Rc" | "Cow", [inner]) => {
                self.is_string(inner, from, aliases_left)
            }
            _ => false,
        }
    }

    /// What `ty` stands for if it names an alias, with the place where the
    /// alias is written. Empty if it does not.
    fn expand(
        &self,
        ty: &Written,
        from: Source<'_>,
        aliases_left: usize,
    ) -> Vec<(Written, Source<'a>)> {
        if aliases_left == 0 {
            return Vec::new();
        }
        // An argument means what it does where it is written, not in the
        // alias's file. All that matters is whether it brings in a string.
        let string = || Written::new("String", Vec::new());
        let settled = |arg: &Written| {
            if self.is_string(arg, from, aliases_left - 1) {
                string()
            } else if self.has_string_error(arg, from, aliases_left - 1) {
                Written::new("Result", vec![Written::new("_", Vec::new()), string()])
            } else {
                Written::new("_", Vec::new())
            }
        };
        let aliases = self.aliases_for(ty, from);
        let args: Vec<Written> = if aliases.is_empty() {
            Vec::new()
        } else {
            ty.args.iter().map(settled).collect()
        };
        aliases
            .into_iter()
            .map(|alias| {
                let place = Source {
                    krate: &alias.krate,
                    path: &alias.path,
                };
                (substitute(&alias.target, alias, &args), place)
            })
            .collect()
    }

    /// The aliases that a path in the file `from` can mean.
    fn aliases_for(&self, ty: &Written, from: Source<'_>) -> Vec<&'a Alias> {
        let (first, rest) = match ty.name.split_once("::") {
            Some((first, rest)) => (first, Some(rest)),
            None => (ty.name.as_str(), None),
        };
        let imported = self.imports.get(&(from.path, first)).copied();
        let full = match (imported, rest) {
            (Some(target), Some(rest)) => format!("{target}::{rest}"),
            (Some(target), None) => target.to_owned(),
            (None, _) => ty.name.clone(),
        };
        let candidates = self
            .aliases
            .get(leaf(&full))
            .into_iter()
            .flatten()
            .copied()
            .filter(|alias| takes(alias, ty.args.len()));
        let Some((root, _)) = full.split_once("::") else {
            if self.defined.contains(&(from.path, first)) {
                return Vec::new();
            }
            // The file's own alias hides one that a glob `use` brings in.
            let (here, elsewhere): (Vec<&Alias>, Vec<&Alias>) = candidates
                .filter(|alias| alias.krate == from.krate)
                .partition(|alias| alias.path == from.path);
            return if here.is_empty() { elsewhere } else { here };
        };
        if matches!(root, "crate" | "self" | "super") {
            return candidates.filter(|a| a.krate == from.krate).collect();
        }
        if let Some(krate) = self.crates.get(root) {
            return candidates.filter(|a| a.krate == *krate).collect();
        }
        // A module that this file declares, or a crate from outside.
        candidates
            .filter(|a| a.krate == from.krate && a.module.split("::").any(|m| m == root))
            .collect()
    }
}

fn leaf(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// Whether an alias can be written with this many type arguments.
fn takes(alias: &Alias, args: usize) -> bool {
    let required = alias.params.iter().filter(|(_, d)| d.is_none()).count();
    (required..=alias.params.len()).contains(&args)
}

/// An alias's target with `args`, or the defaults, for its type parameters.
fn substitute(ty: &Written, alias: &Alias, args: &[Written]) -> Written {
    let parameter = alias.params.iter().position(|(name, _)| *name == ty.name);
    if let Some(index) = parameter
        && let Some(given) = args.get(index).or(alias.params[index].1.as_ref())
    {
        return given.clone();
    }
    let inner = ty.args.iter().map(|arg| substitute(arg, alias, args));
    Written::new(&ty.name, inner.collect())
}

#[cfg(test)]
mod tests {
    use crate::rules::{Finding, assert_none, enforced_in};

    const FILE: &str = "crates/verona-a/src/lib.rs";

    /// The key and line of each finding, all of R10.
    fn keys(findings: &[Finding]) -> Vec<(&str, usize)> {
        findings
            .iter()
            .map(|f| {
                assert_eq!((f.rule, &f.subject), ("R10.result", &f.path));
                (f.key.as_str(), f.line)
            })
            .collect()
    }

    /// The findings for a public function that returns `ty` in a file that
    /// starts with `items`.
    fn returning(items: &str, ty: &str) -> Vec<Finding> {
        let code = format!("{items}\npub fn read() -> {ty} {{ todo!() }}\n");
        enforced_in(&[("verona-a", FILE, &code)])
    }

    #[test]
    fn only_what_a_library_crate_makes_public_is_checked() {
        let code = r"
pub fn open() -> Result<(), String> { todo!() }
fn private() -> Result<(), String> { todo!() }
pub(crate) fn internal() -> Result<(), String> { todo!() }
impl Registry {
    pub async fn register(&self) -> Result<(), &'static str> { todo!() }
    fn check(&self) -> Result<(), &'static str> { todo!() }
}
pub trait Handler {
    fn run(&self) -> Result<(), String>;
    fn name(&self) -> String;
    fn stop(&self) {}
}
trait Local { fn run(&self) -> Result<(), String>; }
mod inner {
    pub fn load() -> Result<(), String> { todo!() }
}
impl Handler for Registry {
    fn run(&self) -> Result<(), String> { todo!() }
}
#[cfg(test)]
pub fn probe() -> Result<(), String> { todo!() }
#[cfg(test)]
mod tests {
    pub fn helper() -> Result<(), String> { todo!() }
    pub trait Fake { fn run(&self) -> Result<(), String>; }
}
";
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(
            keys(&found),
            [
                ("fn open", 2),
                ("impl Registry::fn register", 6),
                ("trait Handler::fn run", 10),
                ("mod inner::fn load", 16),
            ]
        );
        assert_eq!(
            found[2].message,
            "the public `trait Handler::fn run` returns a `Result` whose error is a string"
        );
        assert_none(&enforced_in(&[(
            "verona-cli",
            "crates/verona-cli/src/run.rs",
            code,
        )]));
    }

    #[test]
    fn a_string_error_is_found_anywhere_in_the_return_type() {
        for ty in [
            "Result<(), std::string::String>",
            "Result<(), Box<str>>",
            "Result<(), Cow<'static, str>>",
            "std::result::Result<Vec<u8>, &str>",
            "Option<Result<u8, String>>",
            "(u8, Result<u8, String>)",
            "Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>>",
            "impl Iterator<Item = Result<u8, String>> + '_",
            "Box<dyn Fn(u8) -> Result<u8, String>>",
            "fn(u8) -> Result<u8, String>",
            "Result<Result<u8, String>, ReadError>",
        ] {
            assert_eq!(keys(&returning("", ty)), [("fn read", 2)], "{ty}");
        }
        for ty in [
            "Result<String, ReadError>",
            "Result<&'static str, Box<dyn Error + Send + Sync>>",
            "io::Result<String>",
            "BTreeMap<u8, String>",
            "Result<(), Vec<String>>",
            "Box<dyn Fn(Result<u8, String>)>",
            "fn(Result<u8, String>)",
        ] {
            assert_none(&returning("", ty));
        }
    }

    #[test]
    fn an_alias_is_followed_to_what_it_stands_for() {
        for (items, ty) in [
            ("type Reason = &'static str;", "Result<(), Reason>"),
            ("type Outcome<T> = Result<T, String>;", "Outcome<u8>"),
            (
                "type Result<T> = std::result::Result<T, &'static str>;",
                "Result<u8>",
            ),
            (
                "type Checked<T, E = String> = std::result::Result<T, E>;",
                "Checked<u8>",
            ),
            (
                "type Checked<T, E = ReadError> = std::result::Result<T, E>;",
                "Checked<u8, String>",
            ),
            (
                "type Later<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;",
                "Later<'_, Result<u8, String>>",
            ),
            (
                "type Text = String; type Reason = Text; type Outcome = Result<u8, Reason>;",
                "Option<Outcome>",
            ),
        ] {
            let found = returning(items, ty);
            assert_eq!(keys(&found), [("fn read", 2)], "{items} {ty}");
        }
        for (items, ty) in [
            ("type Outcome<T> = Result<T, ReadError>;", "Outcome<String>"),
            (
                "type Checked<T, E = String> = std::result::Result<T, E>;",
                "Checked<u8, ReadError>",
            ),
            // The prelude's `Result`, beside an alias in an inner module.
            (
                "mod inner { type Result<T> = std::result::Result<T, String>; }",
                "Result<u8, ReadError>",
            ),
        ] {
            assert_none(&returning(items, ty));
        }
    }

    /// The findings for `code` beside a module `mcp` of its crate, which has
    /// aliases of its own, and a crate `verona-b`.
    fn beside(code: &str) -> Vec<Finding> {
        enforced_in(&[
            ("verona-a", FILE, code),
            (
                "verona-a",
                "crates/verona-a/src/registry/mcp.rs",
                "pub type Response<'a> = Pin<Box<dyn Future<Output = Result<u8, Reason>> + 'a>>;\n\
                 type Reason = String;\n\
                 pub type Checked<T, E> = Result<T, E>;\n",
            ),
            (
                "verona-b",
                "crates/verona-b/src/lib.rs",
                "pub type Reply = Result<u8, String>;\n",
            ),
        ])
    }

    #[test]
    fn an_alias_is_found_where_a_path_or_a_use_names_it() {
        for (items, ty) in [
            ("use crate::registry::mcp::Response;", "Response<'_>"),
            ("use registry::mcp;", "mcp::Response<'_>"),
            ("use registry::mcp::{self, Prompt};", "mcp::Response<'_>"),
            ("use registry::mcp::Response as Later;", "Later<'_>"),
            ("use super::*;", "Response<'_>"),
            ("", "crate::registry::mcp::Response<'_>"),
            ("mod registry;", "registry::mcp::Response<'_>"),
            ("use verona_b::Reply;", "Reply"),
            ("", "verona_b::Reply"),
            // An argument is this file's `Text`, which `mcp` does not know.
            (
                "use registry::mcp::Checked; type Text = String;",
                "Checked<u8, Text>",
            ),
        ] {
            let found = beside(&format!("{items}\npub fn read() -> {ty} {{ todo!() }}"));
            assert_eq!(keys(&found), [("fn read", 2)], "{items} {ty}");
        }
        for (items, ty) in [
            ("use reqwest::Response;", "Response"),
            ("", "reqwest::Response"),
            ("use verona_c::Reply;", "Reply"),
            // Nothing brings `Reply` from the other crate into this one.
            ("", "Reply"),
            ("pub struct Response;", "Response"),
            // The error is this file's `Reason`, not the one beside `Response`.
            ("pub struct Reason;", "Result<u8, Reason>"),
            ("type Reason = ReadError;", "Result<u8, Reason>"),
            (
                "use registry::mcp::Checked; pub struct Reason;",
                "Checked<u8, Reason>",
            ),
        ] {
            assert_none(&beside(&format!(
                "{items}\npub fn read() -> {ty} {{ todo!() }}"
            )));
        }
    }

    #[test]
    fn the_string_error_of_a_trait_for_a_public_type_is_reported() {
        let code = r"
pub struct Name(String);
struct Hidden(u8);
impl FromStr for Name {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, Self::Err> { todo!() }
}
impl TryFrom<u8> for Name {
    type Error = &'static str;
    fn try_from(number: u8) -> Result<Self, Self::Error> { todo!() }
}
impl TryFrom<u8> for Hidden {
    type Error = &'static str;
    fn try_from(number: u8) -> Result<Self, Self::Error> { todo!() }
}
impl TryFrom<u16> for Name {
    type Error = NameError;
    fn try_from(number: u16) -> Result<Self, Self::Error> { todo!() }
}
impl Deref for Name {
    type Target = String;
    fn deref(&self) -> &String { todo!() }
}
";
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(
            keys(&found),
            [("impl Name::type Err", 5), ("impl Name::type Error", 9)]
        );
    }

    /// The prompt client's trait before #790 gave it a typed error.
    #[test]
    fn a_boxed_future_behind_an_alias_is_reported_at_the_trait() {
        let code = "\
pub type Response<'a> = Pin<Box<dyn Future<Output = Result<Vec<Message>, String>> + Send + 'a>>;
pub trait PromptClient: Debug + Send + Sync {
    fn get<'a>(&'a self, name: &'a str, arguments: BTreeMap<String, String>) -> Response<'a>;
}
";
        let found = enforced_in(&[("verona-a", FILE, code)]);
        assert_eq!(keys(&found), [("trait PromptClient::fn get", 3)]);
    }

    #[test]
    fn aliases_that_lead_to_each_other_end() {
        let code = "\
pub type First<T> = Vec<Second<T>>;
pub type Second<T> = Vec<First<T>>;
pub fn read() -> First<String> { todo!() }
";
        assert_none(&enforced_in(&[("verona-a", FILE, code)]));
    }
}
