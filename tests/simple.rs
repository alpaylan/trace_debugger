use trace_debugger::init_tracing_to_sqlite;
use tracing::{info, instrument};

#[instrument(ret)]
fn do_work(i: u64) {
    info!(i, phase = "start", "work");
    let _ = i * 2;
    info!(i, phase = "end", "work done");
}

#[test]
fn main() {
    let _writer = init_tracing_to_sqlite("trace.db").expect("init tracer");
    for i in 0..10_000 {
        do_work(i);
    }
}
