//! Count allocation requests in a separate benchmark process (#1065).

mod cases;

use std::{
    alloc::System,
    io::{self, Write},
};

use stats_alloc::{Region, StatsAlloc};

#[global_allocator]
static ALLOCATOR: StatsAlloc<System> = StatsAlloc::system();

const ITERATIONS: u32 = 10_000;

fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "case,emitter,iterations,allocations,reallocations,bytes_allocated"
    )?;
    cases::run(ITERATIONS, |case, emitter, batch| {
        let region = Region::new(&ALLOCATOR);
        batch();
        let stats = region.change();
        // Bytes include positive growth from reallocations.
        writeln!(
            out,
            "{case},{emitter},{ITERATIONS},{},{},{}",
            stats.allocations, stats.reallocations, stats.bytes_allocated
        )
    })
}
