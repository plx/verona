//! The `verona` command-line binary.
//!
//! The `verona` binary: run, inspect, doctor.

mod args;
mod inspect;
mod run;

fn main() {
    // Argument parsing and the commands arrive in #73.
    println!("verona {}", env!("CARGO_PKG_VERSION"));
}
