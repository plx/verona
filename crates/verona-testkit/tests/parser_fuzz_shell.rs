//! Run the shell parser test (#194) separately so Cargo names it on early exit (#614).
//!
//! Bolero draws a new seed for each random input and prints it when the
//! property fails. `BOLERO_RANDOM_SEED=<seed> BOLERO_RANDOM_ITERATIONS=0`
//! replays that input alone. A native fault ends the process before Bolero can
//! print the seed, so `native_fault_regressions` keeps inputs that crashed it.

use verona_syntax::shell::{self, CommandLine};

fn check(input: &[u8]) {
    let text = String::from_utf8_lossy(input);
    match shell::parse(&text) {
        CommandLine::Opaque(source) => assert_eq!(source, text),
        CommandLine::Linear(commands) => {
            for command in commands {
                assert!(text.contains(command.source));
            }
        }
    }
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the test only checks that this returns"
    )]
    let _ = shell::command_pattern(&text);
}

#[test]
fn fuzz_shell() {
    bolero::check!().for_each(check);
}

/// Inputs that crashed this test with SIGSEGV in tree-sitter-bash's brace
/// range scanner, which passes a code point above 255 to C `isdigit` (#720).
#[test]
fn native_fault_regressions() {
    for input in [
        // BOLERO_RANDOM_SEED=23663587386470021370738549329606988273 on 5edae8d:
        // `{` followed by U+916C2.
        b"\xa5{\xf2\x91\x9b\x82\x19\x92\xae\x9d\xe2\x01\x9a\xf8\x0c\x9dE\x80\xaf\xaa\x16\x0f\
          u\xe26%\xc7\xae.+7\x9f8\xb8\xac\xb6\x83\x94\xcd3]1G\xa1\x02%\xd8\x8e\xca\xb3G"
            .as_slice(),
        // The smallest form, as reported in tree-sitter/tree-sitter-bash#337.
        "{\u{31860}".as_bytes(),
        // The second `isdigit` call, which reads the end of a range.
        "echo {1..\u{10ffff}".as_bytes(),
    ] {
        check(input);
    }
}
