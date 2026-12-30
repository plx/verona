//! Time event batches with the ordinary allocator (#1065).

mod cases;

use std::{
    io::{self, Write},
    time::Instant,
};

const ITERATIONS: u32 = 500_000;

fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "case,emitter,iterations,elapsed_ns,ns_per_call")?;
    cases::run(ITERATIONS, |case, emitter, batch| {
        #[expect(
            clippy::disallowed_methods,
            reason = "#1065 measure real elapsed time outside a runtime"
        )]
        let start = Instant::now();
        batch();
        let elapsed = start.elapsed();
        let average = elapsed.as_secs_f64() * 1e9 / f64::from(ITERATIONS);
        writeln!(
            out,
            "{case},{emitter},{ITERATIONS},{},{average:.3}",
            elapsed.as_nanos()
        )
    })
}
