//! A slow, story-shaped run for demo videos: an order pipeline with nested spans
//! and a payment that fails on order #3 (so there's a bug to "step into").
//!
//!   cargo run --example demo -- demo.db
//!
//! Pace it for filming with DEMO_DELAY_MS (default 350):
//!
//!   DEMO_DELAY_MS=600 cargo run --example demo -- demo.db
use std::{thread, time::Duration};
use trace_debugger::tprintln;
use tracing::{info, instrument, warn};

fn pause() {
    let ms = std::env::var("DEMO_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(350);
    thread::sleep(Duration::from_millis(ms));
}

#[instrument(fields(order = id))]
fn validate(id: u64) {
    info!("checking inventory");
    pause();
    tprintln!("order {id}: 3 items in stock");
    pause();
}

#[instrument(fields(order = id))]
fn call_gateway(id: u64, amount_cents: u64) -> bool {
    info!(amount_cents, "contacting payment gateway");
    pause();
    // Every third order gets declined — the "bug" to find by stepping.
    let approved = id % 3 != 0;
    if approved {
        info!("gateway approved");
    } else {
        warn!(code = "insufficient_funds", "gateway declined");
    }
    pause();
    approved
}

#[instrument(fields(order = id))]
fn charge(id: u64) -> bool {
    let amount_cents = 1999 + id * 100;
    info!(amount_cents, "charging card");
    pause();
    let ok = call_gateway(id, amount_cents);
    tprintln!("order {id}: charge {}", if ok { "succeeded" } else { "FAILED" });
    pause();
    ok
}

#[instrument(fields(order = id))]
fn ship(id: u64) {
    info!("printing shipping label");
    pause();
    tprintln!("order {id}: shipped");
    pause();
}

#[instrument(fields(order = id))]
fn process_order(id: u64) {
    info!("received order");
    pause();
    validate(id);
    if charge(id) {
        ship(id);
        info!("order complete");
    } else {
        warn!("order canceled — payment failed");
    }
    pause();
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "demo.db".into());
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
    let _handle = trace_debugger::init_tracing_to_sqlite(&path).expect("init tracer");

    for id in 1..=3 {
        process_order(id);
    }

    // Let the async writer drain before the process exits.
    thread::sleep(Duration::from_millis(500));
    println!("\nwrote trace to {path}");
}
