//! Print declarations from a file and exercise the enabled outline grammars (#149).
use std::env;
use std::error::Error;
use std::fs;

use verona_syntax::outline::{Language, Outline};

#[expect(clippy::print_stdout, reason = "the example prints the outline")]
fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let language = match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("rust") => Language::Rust,
        Some("python") => Language::Python,
        _ => return Err("usage: outline <rust|python> <file>".into()),
    };
    let source = fs::read_to_string(args.next().ok_or("missing source path")?)?;
    for symbol in Outline::parse(language, &source)?.symbols() {
        println!(
            "{}..{}\t{}\t{}",
            symbol.range.start, symbol.range.end, symbol.kind, symbol.name
        );
    }
    Ok(())
}
