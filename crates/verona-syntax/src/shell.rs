//! Conservative Bash syntax for command permission rules (#150).
//!
//! A linear list reports the literal program and arguments of every member,
//! including both sides of a conditional or pipeline. A construct outside the
//! supported grammar makes the whole input opaque. This parser never evaluates
//! shell code, expands a variable, or consults the filesystem.

use tree_sitter::{Node, Parser};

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
    let tree = parser.parse(source, None)?;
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
