//! Conservative Bash syntax for command permission rules (#150).
//!
//! A linear list reports the literal program and arguments of every member,
//! including both sides of a conditional or pipeline. A construct outside the
//! supported grammar makes the whole input opaque. This parser never evaluates
//! shell code, expands a variable, or consults the filesystem.

use tree_sitter::{Decode, Node, Parser, Tree};

/// A shell line and the extent to which its commands can be identified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandLine<'a> {
    /// All members have literal program names and arguments, in source order.
    Linear(Vec<SimpleCommand<'a>>),
    /// The original input, including any plain members of an opaque chain.
    Opaque(&'a str),
}

/// A command whose arguments can be recovered without evaluating shell code.
/// A caller still decides whether this program and its arguments are allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimpleCommand<'a> {
    /// Original spelling, including any accepted redirections.
    pub source: &'a str,
    /// The program name after shell quote removal.
    pub program: String,
    /// The remaining words after quote removal, preserving empty arguments.
    pub arguments: Vec<String>,
}

/// Parses a line as a sequence of simple commands or returns it whole.
/// Supports foreground commands joined by newlines, semicolons, conditionals
/// and pipes. File redirections are opaque except ordinary standard-stream
/// redirects to `/dev/null` and duplication between stdout and stderr.
///
/// ```
/// use verona_syntax::shell::{parse, CommandLine};
/// let CommandLine::Linear(commands) = parse("git status && printf '%s' 'a b'") else {
///     panic!("expected literal commands");
/// };
/// assert_eq!(commands[0].program, "git");
/// assert_eq!(commands[1].arguments, ["%s", "a b"]);
/// assert_eq!(parse("echo \"$HOME\""), CommandLine::Opaque("echo \"$HOME\""));
/// ```
#[must_use]
pub fn parse(source: &str) -> CommandLine<'_> {
    linear(source, false).map_or(CommandLine::Opaque(source), CommandLine::Linear)
}

/// Parses a single command pattern for a permission rule (#187).
/// Uses the same word and quoting rules as [`parse`], with an additional
/// literal `*` character for the matcher's wildcard. Redirects and command
/// chains belong to runtime input and cannot form part of a word pattern.
#[must_use]
pub fn command_pattern(source: &str) -> Option<SimpleCommand<'_>> {
    let mut commands = linear(source, true)?;
    let command = commands.pop()?;
    (commands.is_empty() && command.source == source.trim()).then_some(command)
}

fn linear(source: &str, pattern: bool) -> Option<Vec<SimpleCommand<'_>>> {
    if source.contains('\0') {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let mut pending = vec![source];
    let mut commands = Vec::new();
    let mut breaks = Vec::new();
    while let Some(fragment) = pending.pop() {
        breaks.clear();
        let parsed = parse_commands(&mut parser, fragment, pattern, &mut breaks)?;
        if breaks.is_empty() {
            commands.extend(parsed);
            continue;
        }
        // tree-sitter-bash can absorb a newline into the whitespace between
        // arguments after a pipeline. Reparse the smaller programs on both
        // sides: a reserved word after a break must pass the grammar checks
        // for the start of a command. Preserve original order on the stack.
        breaks.sort_unstable();
        breaks.dedup();
        let mut end = fragment.len();
        for &at in breaks.iter().rev() {
            pending.push(&fragment[at + 1..end]);
            end = at;
        }
        pending.push(&fragment[..end]);
    }
    Some(commands)
}

fn parse_commands<'a>(
    parser: &mut Parser,
    source: &'a str,
    pattern: bool,
    line_breaks: &mut Vec<usize>,
) -> Option<Vec<SimpleCommand<'a>>> {
    let tree = parse_tree(parser, source)?;
    let root = tree.root_node();
    if root.has_error()
        || !spacing(&source[..root.start_byte()])
        || !spacing(&source[root.end_byte()..])
    {
        return None;
    }
    // Walk list nodes iteratively. A long left-associated chain is common
    // in generated commands and should not consume the Rust call stack.
    let mut nodes = vec![root];
    let mut commands = Vec::new();
    while let Some(node) = nodes.pop() {
        if !literal_gaps(node, source) {
            return None;
        }
        match node.kind() {
            "program" | "list" | "pipeline" => {
                let start = nodes.len();
                for child in node.children(&mut node.walk()) {
                    if child.is_named() {
                        nodes.push(child);
                    } else if !matches!(child.kind(), ";" | "&&" | "||" | "|" | "|&" | "\n") {
                        return None;
                    }
                }
                nodes[start..].reverse();
            }
            "command" => {
                command_breaks(node, source, line_breaks);
                commands.push(simple(node, source, node, pattern)?);
            }
            "redirected_statement" if !pattern => {
                let body = node.child_by_field_name("body")?;
                if body.kind() != "command" {
                    return None;
                }
                for child in node.children(&mut node.walk()) {
                    if child != body && !ordinary_redirect(child, source) {
                        return None;
                    }
                }
                command_breaks(node, source, line_breaks);
                command_breaks(body, source, line_breaks);
                commands.push(simple(body, source, node, pattern)?);
            }
            _ => return None,
        }
    }
    (!commands.is_empty()).then_some(commands)
}

/// Parses `source` without letting tree-sitter-bash 0.25.1 pass a code point
/// above U+00FF to C `isdigit` (#720).
///
/// When its external scanner looks for a brace range such as `{1..9}`, it
/// calls `isdigit` on each character after `{` up to the first non-digit, and
/// again after a following `..`. That function accepts only `unsigned char`
/// values and `EOF`. Glibc uses the argument as an index into a table that
/// ends at 255, so a character far above U+00FF reads unmapped memory and the
/// process dies with SIGSEGV. Upstream tracks this as
/// tree-sitter/tree-sitter-bash#337 and #361, and #348 proposes a fix.
///
/// A custom decoder makes the parser read each such character as U+00FF while
/// byte offsets still index `source`. The generated lexer handles every code
/// point above U+007E alike, and in the C locale the scanner's `isw*` checks
/// are false for all of them, so the tree is the one a fixed scanner builds.
/// Only a heredoc delimiter, which the scanner truncates to bytes, could
/// differ, and every heredoc is opaque here. Words still come from `source`.
/// Remove this once a tree-sitter-bash release fixes both calls.
fn parse_tree(parser: &mut Parser, source: &str) -> Option<Tree> {
    let mut hazards = brace_range_hazards(source).peekable();
    if hazards.peek().is_none() {
        return parser.parse(source, None);
    }
    let mut marked = source.as_bytes().to_vec();
    for at in hazards {
        marked[at] = MarkedUtf8::MARK;
    }
    parser.parse_custom_encoding::<MarkedUtf8, _, _>(
        &mut |offset, _| marked.get(offset..).unwrap_or_default(),
        None,
        None,
    )
}

/// Byte offsets of the characters above U+00FF that the brace range scanner
/// would pass to `isdigit`.
fn brace_range_hazards(source: &str) -> impl Iterator<Item = usize> + '_ {
    fn skip_digits(text: &str) -> &str {
        text.trim_start_matches(|c: char| c.is_ascii_digit())
    }
    fn starts_wide(text: &str) -> bool {
        text.chars()
            .next()
            .is_some_and(|c| u8::try_from(c).is_err())
    }
    source.match_indices('{').filter_map(|(brace, _)| {
        let start = skip_digits(&source[brace + 1..]);
        let hazard = if starts_wide(start) {
            start
        } else {
            skip_digits(start.strip_prefix("..")?)
        };
        starts_wide(hazard).then_some(source.len() - hazard.len())
    })
}

/// UTF-8, except that a character whose first byte is [`Self::MARK`] reads as
/// U+00FF.
struct MarkedUtf8;

impl MarkedUtf8 {
    /// A byte that never occurs in UTF-8.
    const MARK: u8 = 0xFF;
}

impl Decode for MarkedUtf8 {
    fn decode(bytes: &[u8]) -> (i32, u32) {
        let continuation = bytes.iter().skip(1).take(3);
        let width = 1 + continuation
            .take_while(|&&byte| byte & 0xC0 == 0x80)
            .count();
        let character = bytes.get(..width).unwrap_or_default();
        let code_point = match character {
            [Self::MARK, ..] => Some('\u{ff}'),
            _ => std::str::from_utf8(character)
                .ok()
                .and_then(|text| text.chars().next()),
        };
        (
            code_point.map_or(-1, |c| u32::from(c).cast_signed()),
            u32::try_from(character.len()).unwrap_or(1),
        )
    }
}

// Only inspect gaps between complete arguments or redirects. Newlines in a
// quoted word and newlines continuing a pipe or conditional are not gaps here.
fn command_breaks(command: Node<'_>, source: &str, breaks: &mut Vec<usize>) {
    let mut end = command.start_byte();
    for child in command.children(&mut command.walk()) {
        if let Some(offset) = source[end..child.start_byte()].find('\n') {
            breaks.push(end + offset);
        }
        end = child.end_byte();
    }
}

fn simple<'a>(
    command: Node<'_>,
    source: &'a str,
    full: Node<'_>,
    pattern: bool,
) -> Option<SimpleCommand<'a>> {
    if !literal_gaps(command, source) {
        return None;
    }
    let mut program = None;
    let mut arguments = Vec::new();
    let mut cursor = command.walk();
    if !cursor.goto_first_child() {
        return None;
    }
    loop {
        let node = cursor.node();
        let raw = &source[node.byte_range()];
        match cursor.field_name() {
            Some("name") => program = Some(literal(raw, pattern)?),
            Some("argument") => arguments.push(literal(raw, pattern)?),
            Some("redirect") if !pattern && ordinary_redirect(node, source) => {}
            _ => return None,
        }
        if !cursor.goto_next_sibling() {
            break;
        }
    }
    let program = program.filter(|name| !name.is_empty())?;
    Some(SimpleCommand {
        source: &source[full.byte_range()],
        program,
        arguments,
    })
}

fn ordinary_redirect(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "file_redirect" || !literal_gaps(node, source) {
        return false;
    }
    let mut cursor = node.walk();
    let mut children = node.children(&mut cursor).peekable();
    let descriptor = children
        .next_if(|n| n.kind() == "file_descriptor")
        .map(|n| &source[n.byte_range()]);
    let Some(operator) = children.next() else {
        return false;
    };
    let Some(destination) = children.next() else {
        return false;
    };
    if children.next().is_some() {
        return false;
    }
    matches!(
        (
            descriptor,
            operator.kind(),
            &source[destination.byte_range()]
        ),
        (None | Some("1" | "2"), ">" | ">>", "/dev/null")
            | (None | Some("0"), "<", "/dev/null")
            | (None | Some("1"), ">&", "2")
            | (Some("2"), ">&", "1")
    )
}

// The grammar also accepts some escaped bytes and whitespace as extras.
// Only ordinary shell separators may disappear between structural nodes.
fn literal_gaps(node: Node<'_>, source: &str) -> bool {
    let mut end = node.start_byte();
    for child in node.children(&mut node.walk()) {
        if !spacing(&source[end..child.start_byte()]) {
            return false;
        }
        end = child.end_byte();
    }
    spacing(&source[end..node.end_byte()])
}

fn spacing(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b' ' | b'\n' | b'\t'))
}

/// Remove quotes only when a parsed argument is wholly literal. Conservative
/// unquoted characters keep globbing, brace expansion and tilde expansion
/// out, including versions of those constructs lexed as plain Bash words.
fn literal(word: &str, pattern: bool) -> Option<String> {
    let mut chars = word.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                let inner = chars.next()?;
                if inner == '\'' {
                    break;
                }
                out.push(inner);
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '$' | '`' | '!' => return None,
                    '\\' => match chars.next()? {
                        '\n' => {}
                        escaped @ ('\\' | '"' | '$' | '`') => out.push(escaped),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    },
                    other => out.push(other),
                }
            },
            '\\' => {
                let escaped = chars.next()?;
                if escaped != '\n' {
                    out.push(escaped);
                }
            }
            '*' if pattern => out.push('*'),
            safe if safe.is_alphanumeric() || "_-./+:,@%=".contains(safe) => out.push(safe),
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn every_member_of_pipelines_on_adjacent_lines_is_preserved() {
        let input = "git status | git status | git log\ngit status && printf ok";
        let CommandLine::Linear(members) = parse(input) else {
            panic!("valid literal chain")
        };
        assert_eq!(
            members.iter().map(|m| m.source).collect::<Vec<_>>(),
            [
                "git status",
                "git status",
                "git log",
                "git status",
                "printf ok"
            ]
        );
    }

    #[test]
    fn literal_words_and_foreground_chains() {
        let cases: &[(&str, &[&[&str]])] = &[
            (
                r#"printf "a\q" "a\$b" 'can'\''t'"#,
                &[&["printf", r"a\q", "a$b", "can't"]],
            ),
            (
                "printf 'first\nsecond' |\n git status | git log\n git status && printf done",
                &[
                    &["printf", "first\nsecond"],
                    &["git", "status"],
                    &["git", "log"],
                    &["git", "status"],
                    &["printf", "done"],
                ],
            ),
            ("git status", &[&["git", "status"]]),
            (
                "git status && cargo fmt || printf done",
                &[&["git", "status"], &["cargo", "fmt"], &["printf", "done"]],
            ),
            (
                "cat a | sort; wc -l b\npwd",
                &[&["cat", "a"], &["sort"], &["wc", "-l", "b"], &["pwd"]],
            ),
            (
                r#"printf '%s' "a b" '' one\ two a'bc'"d""#,
                &[&["printf", "%s", "a b", "", "one two", "abcd"]],
            ),
            (
                "echo 'x;y' 'a|b' '$HOME'",
                &[&["echo", "x;y", "a|b", "$HOME"]],
            ),
            (
                "echo one >/dev/null; printf two 2>&1",
                &[&["echo", "one"], &["printf", "two"]],
            ),
        ];
        for &(source, expected) in cases {
            let CommandLine::Linear(commands) = parse(source) else {
                panic!("opaque: {source}")
            };
            let words: Vec<Vec<&str>> = commands
                .iter()
                .map(|cmd| {
                    std::iter::once(cmd.program.as_str())
                        .chain(cmd.arguments.iter().map(String::as_str))
                        .collect()
                })
                .collect();
            assert_eq!(words, expected, "{source}");
            for cmd in commands {
                assert!(source.contains(cmd.source));
            }
        }
    }

    #[test]
    fn any_unsupported_member_makes_the_entire_input_opaque() {
        for input in [
            "",
            "  ",
            "echo '",
            "echo first &&",
            "(pwd)",
            "echo $(date)",
            "echo \"$HOME\"",
            "cat *.txt",
            "echo foo\r\n",
            "git\u{000b}status",
            "pwd; pwd &",
            "echo `date`",
            "cat file 2> errors.log",
            "pwd | (wc)",
            "pwd && { pwd; }",
            "echo ok > /dev/null extra",
            "echo x 3>/dev/null",
            "echo ~/src",
            "printf x > report",
            "pwd & wait",
            "NAME=x env",
            "for i in a; do echo x; done",
            "echo a\0b",
            "echo {a,b}",
            "cat <<EOF\nvalue\nEOF",
        ] {
            assert_eq!(parse(input), CommandLine::Opaque(input), "{input}");
        }
    }

    #[test]
    fn brace_range_hazards_are_the_characters_isdigit_would_see() {
        let cases: &[(&str, &[usize])] = &[
            ("{\u{31860}", &[1]),
            ("{12\u{4e2d}", &[3]),
            ("{1..\u{4e2d}", &[4]),
            ("{..34\u{4e2d}", &[5]),
            ("{{\u{100}", &[2]),
            ("{\u{4e2d} {9..\u{10ffff}", &[1, 9]),
            // The scanner stops before these reach `isdigit`.
            ("{1.\u{4e2d}", &[]),
            ("{1..2}\u{4e2d}", &[]),
            ("{x\u{4e2d}", &[]),
            ("\u{4e2d}{", &[]),
            // `isdigit` accepts every value up to 255.
            ("{\u{e9}", &[]),
            ("{..\u{ff}", &[]),
        ];
        for &(source, expected) in cases {
            let found: Vec<_> = brace_range_hazards(source).collect();
            assert_eq!(found, expected, "{source:?}");
        }
    }

    #[test]
    fn marked_utf8_decodes_utf8_and_reads_marks_as_u_ff() {
        let text = "a\u{e9}\u{4e2d}\u{1f600}";
        let mut bytes = text.as_bytes();
        for expected in text.chars() {
            let (code_point, width) = MarkedUtf8::decode(bytes);
            assert_eq!(code_point, i32::try_from(u32::from(expected)).unwrap());
            let width = usize::try_from(width).unwrap();
            assert_eq!(width, expected.len_utf8());
            bytes = &bytes[width..];
        }
        let mut marked = "\u{916c2}a".as_bytes().to_vec();
        marked[0] = MarkedUtf8::MARK;
        assert_eq!(MarkedUtf8::decode(&marked), (0xFF, 4));
    }

    // Without the substitute, these read past the C `isdigit` table in
    // tree-sitter-bash, and most end the process with SIGSEGV (#720).
    #[test]
    fn braces_before_wide_characters_parse_as_a_fixed_scanner_would() {
        let quoted: &[(&str, &[&str])] = &[
            ("printf '{\u{31860}'", &["{\u{31860}"]),
            (
                "printf \"{\u{916c2}\" '{12..\u{86f22}' '{..\u{10ffff}}'",
                &["{\u{916c2}", "{12..\u{86f22}", "{..\u{10ffff}}"],
            ),
        ];
        for &(source, arguments) in quoted {
            assert!(brace_range_hazards(source).next().is_some(), "{source:?}");
            let CommandLine::Linear(commands) = parse(source) else {
                panic!("opaque: {source:?}")
            };
            assert_eq!(commands.len(), 1, "{source:?}");
            assert_eq!(commands[0].arguments, arguments, "{source:?}");
            let pattern = command_pattern(source).expect("pattern");
            assert_eq!(pattern.arguments, arguments, "{source:?}");
        }
        for source in [
            "{\u{31860}",
            "echo {\u{916c2}",
            "echo {1..\u{10ffff}",
            "git status; echo {..34\u{f999e}",
        ] {
            assert_eq!(parse(source), CommandLine::Opaque(source), "{source:?}");
            assert_eq!(command_pattern(source), None, "{source:?}");
        }
    }

    proptest! {
        #[test]
        fn literal_commands_remain_distinct_across_mixed_separators(
            separators in prop::collection::vec(0_usize..6, 1..18)
        ) {
            let joins = [" && ", " || ", " | ", "; ", "\n", " |\n "];
            let members: Vec<_> = (0..=separators.len()).map(|n| format!("printf 'line {n}\ncontinued'")).collect();
            let mut source = members[0].clone();
            for (index, separator) in separators.iter().enumerate() {
                source.push_str(joins[*separator]);
                source.push_str(&members[index + 1]);
            }
            let CommandLine::Linear(parsed) = parse(&source) else {
                return Err(TestCaseError::fail(format!("opaque: {source}")));
            };
            prop_assert_eq!(parsed.iter().map(|command| command.source).collect::<Vec<_>>(), members);
        }

        #[test]
        fn quoted_arguments_and_chain_members_survive_in_order(
            inputs in prop::collection::vec(prop::collection::vec("[^'\\x00\\r\\n]{0,12}", 0..5), 1..6)
        ) {
            let segments: Vec<_> = inputs.iter().map(|args| {
                let mut segment = String::from("printf");
                for arg in args { segment.push_str(" '"); segment.push_str(arg); segment.push('\''); }
                segment
            }).collect();
            let source = segments.join(" && ");
            let CommandLine::Linear(commands) = parse(&source) else {
                return Err(TestCaseError::fail(format!("opaque: {source}")));
            };
            for ((command, segment), args) in commands.iter().zip(&segments).zip(&inputs) {
                prop_assert_eq!(command.source, segment);
                prop_assert_eq!(&command.arguments, args);
            }
            prop_assert_eq!(commands.len(), inputs.len());
            let redirected = format!("{source} > output.txt");
            prop_assert_eq!(parse(&redirected), CommandLine::Opaque(&redirected));
        }
    }
}
