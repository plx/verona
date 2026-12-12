//! Run the shell parser test (#194) separately so Cargo names it on early exit (#614).

use verona_syntax::shell::{self, CommandLine};

#[test]
fn fuzz_shell() {
    bolero::check!().for_each(|input: &[u8]| {
        let text = String::from_utf8_lossy(input);
        match shell::parse(&text) {
            CommandLine::Opaque(source) => assert_eq!(source, text),
            CommandLine::Linear(commands) => {
                for command in commands {
                    assert!(text.contains(command.source));
                }
            }
        }
        let _ = shell::command_pattern(&text);
    });
}
