//! Source outlines, symbol lookup, and syntax-aware chunks (#149).

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::ops::Range;

use thiserror::Error;
use tree_sitter::{Node, Parser, Tree};

/// Source grammar to use. Each grammar has a Cargo feature of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// Rust items, fields, variants and implementations.
    Rust,
    /// Python classes and functions, including async and nested definitions.
    Python,
}

impl Language {
    #[cfg_attr(
        all(feature = "rust", feature = "python"),
        expect(
            clippy::unnecessary_wraps,
            reason = "disabled grammars return None in reduced feature builds"
        )
    )]
    pub(crate) fn grammar(self) -> Option<tree_sitter::Language> {
        match self {
            #[cfg(feature = "rust")]
            Self::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            #[cfg(feature = "python")]
            Self::Python => Some(tree_sitter_python::LANGUAGE.into()),
            #[cfg(not(all(feature = "rust", feature = "python")))]
            _ => None,
        }
    }
}

/// Why structural parsing could not start or produce a tree.
#[derive(Debug, Error)]
pub enum ParseError {
    /// Enable the corresponding Cargo feature to include this grammar.
    #[error("the {0:?} grammar is disabled")]
    Disabled(Language),
    /// Tree-sitter uses 32-bit byte offsets.
    #[error("source exceeds the maximum tree-sitter byte offset")]
    TooLarge,
    /// The grammar could not be loaded by this version of Tree-sitter.
    #[error(transparent)]
    Grammar(#[from] tree_sitter::LanguageError),
    /// The parser stopped before producing a tree.
    #[error("parsing stopped before a tree was available")]
    Incomplete,
}

/// A declaration in source order. Byte ranges are half-open UTF-8 offsets.
#[derive(Debug, PartialEq, Eq)]
pub struct Symbol<'src> {
    /// Name as written. For Rust implementations this is the implemented type.
    pub name: &'src str,
    /// Grammar node kind, such as `struct_item` or `function_definition`.
    pub kind: Box<str>,
    /// Declaration range, including any Python decorators.
    pub range: Range<usize>,
    /// Byte range of the name within the declaration.
    pub name_range: Range<usize>,
    /// Index of the nearest enclosing symbol in the same outline.
    pub parent: Option<usize>,
}

/// A structural view of one source file. Syntax errors leave the recoverable
/// declarations and original bytes available to callers.
#[derive(Debug)]
pub struct Outline<'src> {
    source: &'src str,
    tree: Tree,
    symbols: Vec<Symbol<'src>>,
}

impl<'src> Outline<'src> {
    /// Parse a complete file and collect named declarations in source order.
    ///
    /// # Errors
    ///
    /// Fails if the grammar is disabled or incompatible, the file exceeds
    /// Tree-sitter's offset limit, or parsing stops before producing a tree.
    pub fn parse(language: Language, source: &'src str) -> Result<Self, ParseError> {
        let grammar = language.grammar().ok_or(ParseError::Disabled(language))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the conversion error says only that the length does not fit, as TooLarge does"
        )]
        u32::try_from(source.len()).map_err(|_| ParseError::TooLarge)?;
        let mut parser = Parser::new();
        parser.set_language(&grammar)?;
        let tree = parser.parse(source, None).ok_or(ParseError::Incomplete)?;
        let mut pending = vec![(tree.root_node(), None)];
        let mut symbols = Vec::new();
        while let Some((node, mut parent)) = pending.pop() {
            if let Some(name) = symbol_name(language, node)
                .filter(|n| !n.is_missing() && !n.is_error() && !n.byte_range().is_empty())
            {
                let name_range = name.byte_range();
                let declaration = node
                    .parent()
                    .filter(|p| p.kind() == "decorated_definition")
                    .unwrap_or(node);
                symbols.push(Symbol {
                    name: &source[name_range.clone()],
                    kind: node.kind().into(),
                    range: declaration.byte_range(),
                    name_range,
                    parent,
                });
                parent = Some(symbols.len() - 1);
            }
            let start = pending.len();
            pending.extend(
                node.named_children(&mut node.walk())
                    .map(|child| (child, parent)),
            );
            pending[start..].reverse();
        }
        Ok(Self {
            source,
            tree,
            symbols,
        })
    }

    /// Whether Tree-sitter recovered from malformed or incomplete input.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.tree.root_node().has_error()
    }

    /// Declarations in source order, with parent indices for nested outlines.
    #[must_use]
    pub fn symbols(&self) -> &[Symbol<'src>] {
        &self.symbols
    }

    /// Map each spelling to all of its declaration indices in source order.
    #[must_use]
    pub fn symbol_map(&self) -> BTreeMap<&'src str, Vec<usize>> {
        let mut by_name = BTreeMap::new();
        for (index, symbol) in self.symbols.iter().enumerate() {
            by_name
                .entry(symbol.name)
                .or_insert_with(Vec::new)
                .push(index);
        }
        by_name
    }

    /// Partition the full source into contiguous byte ranges, keeping whole
    /// subtrees whenever they fit. A token, string, comment or gap between
    /// named nodes may exceed the budget. The empty file has no chunks.
    #[must_use]
    pub fn chunks(&self, budget: NonZeroUsize) -> Vec<Range<usize>> {
        enum Part<'tree> {
            Node(Node<'tree>),
            Gap(Range<usize>),
        }
        let root = self.tree.root_node();
        let mut pending = vec![
            Part::Gap(root.end_byte()..self.source.len()),
            Part::Node(root),
            Part::Gap(0..root.start_byte()),
        ];
        let mut chunks: Vec<Range<usize>> = Vec::new();
        while let Some(part) = pending.pop() {
            let bytes = match part {
                Part::Gap(bytes) => bytes,
                Part::Node(node) => {
                    let bytes = node.byte_range();
                    let kind = node.kind();
                    if bytes.len() > budget.get()
                        && node.named_child_count() > 0
                        && !kind.contains("string")
                        && !kind.contains("comment")
                    {
                        let start = pending.len();
                        let mut offset = bytes.start;
                        for child in node.named_children(&mut node.walk()) {
                            pending.push(Part::Gap(offset..child.start_byte()));
                            pending.push(Part::Node(child));
                            offset = child.end_byte();
                        }
                        pending.push(Part::Gap(offset..bytes.end));
                        pending[start..].reverse();
                        continue;
                    }
                    bytes
                }
            };
            if !bytes.is_empty() {
                if let Some(last) = chunks.last_mut()
                    && bytes.end - last.start <= budget.get()
                {
                    last.end = bytes.end;
                } else {
                    chunks.push(bytes);
                }
            }
        }
        chunks
    }
}

fn symbol_name(language: Language, node: Node<'_>) -> Option<Node<'_>> {
    let field = match (language, node.kind()) {
        (Language::Rust, "impl_item") => "type",
        (
            Language::Rust,
            "function_item"
            | "function_signature_item"
            | "struct_item"
            | "enum_item"
            | "enum_variant"
            | "field_declaration"
            | "mod_item"
            | "trait_item"
            | "type_item"
            | "associated_type"
            | "const_item"
            | "static_item"
            | "union_item"
            | "macro_definition",
        )
        | (Language::Python, "class_definition" | "function_definition") => "name",
        _ => return None,
    };
    node.child_by_field_name(field)
}
