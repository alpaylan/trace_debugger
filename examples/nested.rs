//! Generate a small trace with nested spans, to exercise the call-stack in the
//! debug adapter / web UI.
//!
//!   cargo run --example nested -- nested.db
//!
//! Then point the adapter or server at the produced database.
use std::{thread, time::Duration};
use tracing::{info, instrument};

#[instrument]
fn inner(x: u64) {
    info!(x, squared = x * x, "inner computing");
}

#[instrument]
fn middle(n: u64) {
    info!(n, "middle: begin");
    for i in 0..n {
        inner(i);
    }
    info!(n, "middle: end");
}

#[instrument]
fn outer(label: &str) {
    info!(label, "outer: begin");
    middle(3);
    info!(label, "outer: end");
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "nested.db".into());
    // Start from a clean database so ids/counts are predictable.
    let _ = std::fs::remove_file(&path);
    let _handle = trace_debugger::init_tracing_to_sqlite(&path).expect("init tracer");

    outer("first");
    outer("second");

    // The writer runs on a background thread fed by a channel; give it a moment
    // to drain before the process exits. (There is no explicit flush API yet.)
    thread::sleep(Duration::from_millis(300));
    println!("wrote trace to {path}");
}
