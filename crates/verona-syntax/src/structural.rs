//! Structural queries and rewrite plans for the search and edit tools (#183).

use crate::outline::Language;
use ast_grep_core::{
    AstGrep, Language as PatternLanguage, Matcher, NodeMatch, Pattern, PatternError,
    matcher::PatternBuilder,
    replacer::{Replacer, TemplateFix},
    tree_sitter::{LanguageExt, StrDoc},
};
use std::{borrow::Cow, ops::Range};
use thiserror::Error;

#[derive(Clone, Debug)]
struct Grammar {
    language: tree_sitter::Language,
    marker: char,
}

impl PatternLanguage for Grammar {
    // Both grammars require valid identifiers for metavariables.
    fn pre_process_pattern<'a>(&self, query: &'a str) -> Cow<'a, str> {
        if !query.contains('$') {
            return Cow::Borrowed(query);
        }
        let mut expanded = String::with_capacity(query.len());
        let mut chars = query.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '$' {
                expanded.push(c);
                continue;
            }
            let mut count = 1;
            while chars.next_if_eq(&'$').is_some() {
                count += 1;
            }
            let meta = count == 3
                || chars
                    .peek()
                    .is_some_and(|c| c.is_ascii_uppercase() || *c == '_');
            expanded.extend(std::iter::repeat_n(
                if meta { self.marker } else { '$' },
                count,
            ));
        }
        Cow::Owned(expanded)
    }

    fn expando_char(&self) -> char {
        self.marker
    }
    fn kind_to_id(&self, kind: &str) -> u16 {
        self.language.id_for_node_kind(kind, true)
    }
    fn field_to_id(&self, field: &str) -> Option<u16> {
        self.language
            .field_id_for_name(field)
            .map(std::num::NonZeroU16::get)
    }
    fn build_pattern(&self, builder: &PatternBuilder<'_>) -> Result<Pattern, PatternError> {
        builder.build(|src| {
            let doc = StrDoc::try_new(src, self.clone())?;
            // Pattern construction recurses down the pattern tree. Validate
            // depth with an iterative cursor before handing the tree over.
            let mut cursor = doc.tree.walk();
            loop {
                if cursor.depth() > 128 {
                    return Err("pattern nesting exceeds 128".into());
                }
                if cursor.goto_first_child() {
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        drop(cursor);
                        return Ok(doc);
                    }
                }
            }
        })
    }
}

impl LanguageExt for Grammar {
    fn get_ts_language(&self) -> tree_sitter::Language {
        self.language.clone()
    }
}

/// A compiled ast-grep pattern for one grammar. It never opens a file.
#[derive(Debug)]
pub struct Query {
    grammar: Grammar,
    pattern: Pattern,
}

/// An exact, half-open byte range in the original UTF-8 input and its
/// replacement. Ranges in a plan are ordered and never overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    /// Byte range before applying any replacements.
    pub range: Range<usize>,
    /// Instantiated template including the matched node's indentation.
    pub text: String,
}

/// A query or replacement that cannot be applied as specified.
#[derive(Debug, Error)]
pub enum StructuralError {
    /// The requested grammar is unavailable or the input cannot be parsed.
    #[error("could not parse source with the selected grammar")]
    Parse,
    /// The pattern must parse as one ast-grep pattern.
    #[error("invalid structural pattern, expected a single syntax node")]
    Pattern,
    /// The pattern is only a variadic capture, which stands for no single node.
    #[error(
        "a structural pattern cannot be only a sequence such as $$$ARGS: capture one node with $VALUE, or put the sequence inside a larger pattern"
    )]
    LoneSequence,
    /// The pattern did not parse, or it is nested too deeply. This holds why.
    #[error("could not parse the structural pattern: {0}")]
    PatternParse(String),
    /// A template refers to a name the pattern did not capture.
    #[error("replacement contains a metavariable missing from the pattern")]
    Unbound,
    /// Invalid source or output cannot be rewritten reliably.
    #[error("structural edits require syntactically complete input and output")]
    Syntax,
    /// Refuse excessive input or expansion.
    #[error("structural pattern, match count or replacement exceeds its limit")]
    Limit,
    /// The pattern has no matches in the file.
    #[error("structural pattern matched no nodes in this file")]
    NoMatch,
    /// A unique match was requested.
    #[error("structural pattern matched more than one node, narrow it or set replace_all")]
    Ambiguous,
}

fn refused(error: PatternError) -> StructuralError {
    match error {
        PatternError::Parse(why) => StructuralError::PatternParse(why),
        PatternError::RootMultiMetaVar(_) => StructuralError::LoneSequence,
        // Each says that the pattern is not one node, and quotes it with
        // Verona's own marker in place of `$`.
        PatternError::NoContent(_)
        | PatternError::MultipleNode(_)
        | PatternError::InvalidKind(_)
        | PatternError::NoSelectorInContext { .. } => StructuralError::Pattern,
    }
}

const MAX_MATCHES: usize = 65_536;
const MAX_PATTERN_BYTES: usize = 16 * 1024;

impl Query {
    /// Compile a single pattern with named (`$VALUE`) and variadic (`$$$ARGS`) captures.
    ///
    /// # Errors
    /// Rejects invalid patterns and patterns larger than 16 KiB.
    pub fn new(language: Language, pattern: &str) -> Result<Self, StructuralError> {
        if pattern.len() > MAX_PATTERN_BYTES {
            return Err(StructuralError::Limit);
        }
        // Pick a legal identifier character absent from this pattern. This
        // keeps literal Unicode identifiers from turning into wildcards.
        let occupied = pattern.chars().collect::<std::collections::BTreeSet<_>>();
        let marker = std::iter::once('µ')
            .chain('一'..='龥')
            .find(|c| !occupied.contains(c))
            .ok_or(StructuralError::Pattern)?;
        let grammar = Grammar {
            language: language.grammar().ok_or(StructuralError::Parse)?,
            marker,
        };
        let pattern = Pattern::try_new(pattern, grammar.clone()).map_err(refused)?;
        if pattern.has_error() {
            return Err(StructuralError::Pattern);
        }
        Ok(Self { grammar, pattern })
    }

    fn parse(&self, source: &str) -> Result<AstGrep<StrDoc<Grammar>>, StructuralError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "the conversion error says only that the length does not fit, as Limit does"
        )]
        u32::try_from(source.len()).map_err(|_| StructuralError::Limit)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "ast-grep's error says only that Tree-sitter gave no tree for this grammar, as Parse does"
        )]
        AstGrep::try_new(source, self.grammar.clone()).map_err(|_| StructuralError::Parse)
    }

    /// Return the outermost matches in source order. Search accepts files
    /// with recoverable syntax errors.
    ///
    /// # Errors
    /// Fails if parsing fails or more than 65,536 ranges would be returned.
    pub fn ranges(&self, source: &str) -> Result<Vec<Range<usize>>, StructuralError> {
        self.collect(source, None, usize::MAX, true)
            .map(|matches| matches.into_iter().map(|m| m.range).collect())
    }

    /// Instantiate a replacement once per outermost match, without modifying
    /// the source. When `all` is false, require exactly one match.
    ///
    /// # Errors
    /// Fails on invalid input, undefined captures, ambiguous or absent
    /// matches, invalid resulting syntax, or output larger than `max_bytes`.
    pub fn plan(
        &self,
        source: &str,
        template: &str,
        all: bool,
        max_bytes: usize,
    ) -> Result<Vec<Replacement>, StructuralError> {
        let fix = Template::new(template, self)?;
        let edits = self.collect(source, Some(&fix), max_bytes, all)?;
        if edits.is_empty() {
            return Err(StructuralError::NoMatch);
        }
        let mut next = String::new();
        let mut at = 0;
        for edit in &edits {
            next.push_str(&source[at..edit.range.start]);
            next.push_str(&edit.text);
            at = edit.range.end;
        }
        next.push_str(&source[at..]);
        if next.len() > max_bytes {
            return Err(StructuralError::Limit);
        }
        complete(&self.parse(&next)?)?;
        Ok(edits)
    }

    fn collect(
        &self,
        source: &str,
        fix: Option<&Template<'_>>,
        max_bytes: usize,
        all: bool,
    ) -> Result<Vec<Replacement>, StructuralError> {
        let tree = self.parse(source)?;
        if fix.is_some() {
            complete(&tree)?;
        }
        let mut edits = Vec::new();
        let mut end = 0;
        let mut inserted = 0usize;
        for found in tree.root().find_all(&self.pattern) {
            let mut range = found.range();
            if range.start < end {
                continue;
            }
            if !all && !edits.is_empty() {
                return Err(StructuralError::Ambiguous);
            }
            if edits.len() == MAX_MATCHES {
                return Err(StructuralError::Limit);
            }
            if let Some(len) = self.pattern.get_match_len(found.get_node().clone()) {
                range.end = range.start.checked_add(len).ok_or(StructuralError::Parse)?;
            }
            if range.is_empty() || source.get(range.clone()).is_none() {
                return Err(StructuralError::Parse);
            }
            end = range.end;
            let text = if let Some(fix) = fix {
                let text = fix.render(&found, source, max_bytes - inserted)?;
                inserted += text.len();
                text
            } else {
                String::new()
            };
            edits.push(Replacement { range, text });
        }
        Ok(edits)
    }
}

/// ast-grep's templates omit a missing binding. For an edit, silently
/// dropping a capture (including using $ARG for $$$ARG) can remove code.
struct Template<'a> {
    fix: TemplateFix,
    captures: Vec<(&'a str, bool)>,
    text_len: usize,
    lines: usize,
    indent: usize,
}

impl<'a> Template<'a> {
    fn new(text: &'a str, query: &Query) -> Result<Self, StructuralError> {
        if text.len() > MAX_PATTERN_BYTES {
            return Err(StructuralError::Limit);
        }
        // Its error type has no variants, so a template always parses.
        let Ok(fix) = TemplateFix::try_new(text, &query.grammar);
        let used = fix.used_vars();
        if !used.is_subset(&query.pattern.defined_vars()) {
            return Err(StructuralError::Unbound);
        }
        // Preserve occurrence count and arity, which used_vars discards.
        let mut captures = Vec::new();
        for (at, _) in text.match_indices('$') {
            let suffix = &text[at + 1..];
            let end = suffix
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(suffix.len());
            let name = &suffix[..end];
            if used.contains(name) {
                captures.push((name, text[..at].ends_with("$$")));
            }
        }
        Ok(Self {
            fix,
            captures,
            text_len: text.len(),
            lines: text.matches('\n').count(),
            indent: text.lines().map(leading_spaces).max().unwrap_or(0),
        })
    }

    fn render(
        &self,
        found: &NodeMatch<'_, StrDoc<Grammar>>,
        source: &str,
        remaining: usize,
    ) -> Result<String, StructuralError> {
        let env = found.get_env();
        // Bound repeated interpolation before the library allocates its
        // output. Allow room for indentation the renderer may remove.
        let ceiling = remaining
            .saturating_mul(2)
            .saturating_add(MAX_PATTERN_BYTES);
        // Only the leading spaces on the line can be carried across the
        // template. Cap the scan for very long lines using the renderer's
        // lookbehind window (ast-grep-core 0.51.3).
        let at = found.range().start;
        let prefix = &source.as_bytes()[at.saturating_sub(512)..at];
        let indent = prefix
            .rsplit(|&b| b == b'\n')
            .next()
            .unwrap_or_default()
            .iter()
            .take_while(|&&b| b == b' ')
            .count();
        let mut size = self
            .text_len
            .saturating_add(indent.saturating_mul(self.lines));
        for &(name, multiple) in &self.captures {
            let range = if multiple {
                let nodes = env.get_labels(name).ok_or(StructuralError::Unbound)?;
                match (nodes.first(), nodes.last()) {
                    (Some(first), Some(last)) => first.range().start..last.range().end,
                    _ => continue,
                }
            } else {
                env.get_match(name).ok_or(StructuralError::Unbound)?.range()
            };
            let captured = source.get(range).ok_or(StructuralError::Parse)?;
            let padding = (self.indent + indent).saturating_mul(captured.matches('\n').count());
            size = size.saturating_add(captured.len()).saturating_add(padding);
            if size > ceiling {
                return Err(StructuralError::Limit);
            }
        }
        if size > ceiling {
            return Err(StructuralError::Limit);
        }
        let bytes = self.fix.generate_replacement(found);
        if bytes.len() > remaining {
            return Err(StructuralError::Limit);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the template and the captured nodes are UTF-8, so a fault can only be in how ast-grep joined them, and the UTF-8 error holds the source"
        )]
        String::from_utf8(bytes).map_err(|_| StructuralError::Parse)
    }
}

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn complete(tree: &AstGrep<StrDoc<Grammar>>) -> Result<(), StructuralError> {
    if tree.root().dfs().any(|n| n.is_error() || n.is_missing()) {
        return Err(StructuralError::Syntax);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
