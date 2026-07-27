//! Demonstrate breakpointable `println!`s via `tprintln!`.
//!
//!   cargo run --example prints -- prints.db
use std::{thread, time::Duration};
use trace_debugger::tprintln;
use tracing::{info, instrument};

#[instrument]
fn step(i: u64) {
    info!(i, "structured event");
    tprintln!("plain print number {i}"); // captured with this file:line
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "prints.db".into());
    let _ = std::fs::remove_file(&path);
    let _handle = trace_debugger::init_tracing_to_sqlite(&path).expect("init tracer");

    for i in 0..3 {
        step(i);
    }
    tprintln!("done at top level");

    thread::sleep(Duration::from_millis(300));
    println!("wrote trace to {path}");
}
