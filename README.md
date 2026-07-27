# Rust Log‑Time Debugger (Tracer)

## Example usage crate (optional) — paste into any binary

```rust
// in your main.rs
use trace_debugger::init_tracing_to_sqlite;
use tracing::{info, instrument};

#[instrument]
fn do_work(i: u64) {
    info!(i, phase = "start", "work");
    let _ = i * 2;
    info!(i, phase = "end", "work done");
}

fn main() {
    let _writer = init_tracing_to_sqlite("trace.db").expect("init tracer");
    for i in 0..10_000 {
        do_work(i);
    }
}
```

## How to run

1) **Collect traces** in any Rust program:

```rust
let _writer = trace_debugger::init_tracing_to_sqlite("trace.db").unwrap();
// … run your workload, emit tracing events/spans …
```

Or run the bundled example, which emits **nested spans** (handy for trying the call
stack in the debugger):

```bash
cargo run --example nested -- nested.db
```

### Breakpointable `println!`s

`println!`/`print!` carry no source location at runtime, so they can't be
breakpointed by line. Use the drop-in `tprintln!` / `tprint!` macros instead: they
still write to stdout **and** record a `PRINT`-level event at the call site, so
prints appear in the event stream and honor line breakpoints like any event.

```rust
use trace_debugger::tprintln;
tprintln!("order {id} shipped");   // prints, and is breakpointable at this line
```

See `examples/prints.rs`.

2) **Browse in VS Code (Debug Adapter)**

This repo includes a minimal Debug Adapter (`src/bin/trace_dap.rs`) that replays a
trace through VS Code's debugger UI, plus the VS Code extension that hosts it in
`vscode/trace-debugger/`. The adapter speaks the Debug Adapter Protocol over stdio
and expects a `launch` request with:

```json
{ "command": "launch", "arguments": { "dbPath": "trace.db", "cwd": "/path/to/workspace" } }
```

### Using it on another project

The adapter lives here, but the projects you debug don't — so install it once and
every project can find it:

```bash
cargo install --path . --bin trace_dap     # -> ~/.cargo/bin/trace_dap
```

The extension looks for the adapter in `traceDebugger.adapterPath`, then the
workspace's `target/{debug,release}`, then `~/.cargo/bin`, then `PATH`.
(`~/.cargo/bin` is checked explicitly: a VS Code launched from the Dock doesn't
inherit the shell `PATH`.)

To capture traces from another Rust project, add the capture layer to it:

```toml
[dependencies]
trace_debugger = { path = "/path/to/trace_debugger", default-features = false }
tracing = "0.1"
```

`default-features = false` takes only the capture layer, without the web/collector
tooling's dependencies. Then route a module's existing prints through the tracer
with a single line — the call sites don't change, and they gain a file/line and a
call stack:

```rust
use trace_debugger::tprintln as println;
```

In tests, install capture once per process and flush before the process exits
(otherwise the last events are lost):

```rust
trace_debugger::init_once("myapp.db");
// … exercise the code …
trace_debugger::flush();
```

### Running the adapter from this repo

1. Build the adapter once (faster than the `cargo run` fallback): `cargo build --bin trace_dap`
2. Open the `vscode/trace-debugger` folder in VS Code and press **F5** ("Run Extension") to launch an Extension Development Host. (The extension is plain JavaScript — no build step.)
3. In the Development Host window, open this project folder and go to **Run and Debug → "Trace: Open trace.db"**.
4. Press Run. The extension launches `trace_dap` (prefers `target/debug/trace_dap`, falls back to `cargo run --bin trace_dap`), passing `cwd` so crate-relative source paths (e.g. `src/main.rs`) resolve to files the editor can open.

Extension settings (`traceDebugger.*`): `adapterPath` (override the adapter binary),
`log` / `logFile` (enable adapter logging).

The adapter supports:
- threads, stackTrace, scopes, variables
- **call stack**: the top frame is the log event; below it are the enclosing spans
  (innermost → root), reconstructed from each event's `span_id` → `parent_id` chain.
  Selecting a frame shows that span's fields and metadata (id, parent, duration).
- next/stepIn/stepOut
- **reverse execution** — `stepBack` and `reverseContinue` (DAP's
  `supportsStepBack`), so VS Code shows Step Back and Reverse Continue in the
  debug toolbar. The run is already recorded, so stepping backwards is just
  moving the cursor; reaching the start leaves the session alive (unlike running
  off the end) so you can step forward again.
- setBreakpoints (by file:line; absolute and crate-relative paths both match)
- continue (jumps to next matching breakpoint; parks at the end otherwise)
- **replayed program output** — each stop writes the record's text to the Debug
  Console (`stdout`/`stderr` by level, with a clickable source link), which is
  where multi-line output renders with its line breaks intact. Multi-line
  variable values are expandable line by line in the Variables panel, since the
  UI renders a value on one line.

All outgoing messages are built in one place (the `proto` module in
`src/bin/trace_dap.rs`) so field names/casing can't drift per call site.

### Protocol conformance

`tests/dap_protocol.rs` drives the real adapter binary through a full session and
validates **every emitted message against the official DAP JSON schema**
(`tests/fixtures/debugAdapterProtocol.json`), matching responses by `request_seq`
exactly like a real client, and asserting the invariants that have bitten us:
stdout carries only protocol (nothing before the `initialize` response), `seq` is
strictly increasing, the launch handshake completes, and the call stack is
reconstructed from the span chain. Run:

```bash
cargo test --test dap_protocol
```

---

## Web UI (Axum + Vite React)

Dev:

```bash
# 1) Start API (defaults: db=trace.db, port=3000)
cargo run --bin server -- --db-path trace.db --port 3000

# 2) Start frontend (proxies /api to :3000)
cd web
npm install
npm run dev
```

The UI is fully server-backed: it calls `/api/events` (FTS5 search + `LIMIT/OFFSET`
pagination), `/api/event/:id`, and `/api/source` — no client-side database. The
event list is virtualized and pages in more rows on scroll, so it stays responsive
on traces with hundreds of thousands of events.

Open the URL printed by Vite (usually `http://localhost:5173`) and use:

- Search box to filter events (server FTS5 over message/fields/level/file)
- Click an event to view details and source (if file path is resolvable)
- Scroll the event list to load more; Step/Continue to walk breakpoints

Prod (serve static):

```bash
cd web
npm install
npm run build
# Then serve dist via Axum:
cd ..
cargo run --bin server -- --db-path trace.db --port 3000 --static-dir web/dist
# open http://localhost:3000
```

---

## Load and Performance Tests

There is a high-load integration test suite in `tests/high_load.rs`:

- Fast planner/index regression test (runs with normal `cargo test`)
- Heavy latency test (ignored by default; run manually)

Run only the load-test target:

```bash
cargo test --test high_load -- --nocapture
```

Run the heavy scenario:

```bash
cargo test --test high_load -- --ignored --nocapture
```

Optional tuning env vars for the heavy scenario:

- `TRACE_LOAD_EVENTS` (default `200000`)
- `TRACE_LOAD_ITERS` (default `40`)
- `TRACE_LOAD_MAX_RECENT_AVG_MS` (default `1200`)
- `TRACE_LOAD_MAX_SEARCH_AVG_MS` (default `1500`)
- `TRACE_LOAD_SEARCH_MODE` (`fts` default; set `like` to profile legacy LIKE search)

Example:

```bash
TRACE_LOAD_EVENTS=500000 TRACE_LOAD_ITERS=60 cargo test --test high_load -- --ignored --nocapture
```

Compare search modes:

```bash
TRACE_LOAD_SEARCH_MODE=like cargo test --test high_load high_load_query_latency_regression -- --ignored --nocapture
TRACE_LOAD_SEARCH_MODE=fts cargo test --test high_load high_load_query_latency_regression -- --ignored --nocapture
```

---

## Demo

`examples/demo.rs` is a slow, story-shaped run (an order pipeline where order #3's
payment is declined) with nested spans and a mix of `info!` / `warn!` / `tprintln!`
— good for screen recordings and for seeing a real call stack when you step.

```bash
# "logs -> database" split view (left: the app; right: SQLite rows appearing)
scripts/demo.sh demo.db            # uses tmux if available; DEMO_DELAY_MS to pace

# then open the produced trace as a debugger:
cargo run --bin server -- --db-path demo.db --static-dir web/dist   # web UI
# or point the VS Code "Trace: Open …" launch config at demo.db
```

## The companion `.log`

Every writer emits a plain-text `trace.log` beside `trace.db`, in the same step, so
the two never drift. Each record starts with its **event id**, which joins it back
to the database, and prints its full text — multi-line output keeps its line breaks
— while staying greppable and tailable (`tail -f trace.log`). See
[`docs/log-companion.md`](docs/log-companion.md).

```
27    2026-07-22T12:04:33.441Z  WARN   examples/demo.rs:38  gateway declined  code=insufficient_funds
```

## Multi-language support

The DAP adapter and the server/web UI are language-agnostic — they read only the
SQLite schema. Supporting other languages means writing a **collector** that
produces that schema; the consumers are unchanged. The schema is a versioned
contract: [`schema/schema_v1.sql`](schema/schema_v1.sql) +
[`schema/README.md`](schema/README.md). See
[`docs/scaling-languages.md`](docs/scaling-languages.md) for the full plan.

A **collector daemon** (`src/bin/collector.rs`) ingests the NDJSON
[wire format](docs/wire-format-v1.md) and writes schema v1, so thin per-language
SDKs can feed the same tools. Example — a Python trace, debuggable by the same adapter:

```bash
cargo run --bin collector -- --db py.db --socket /tmp/trace.sock &
TRACE_COLLECTOR_SOCK=/tmp/trace.sock python3 collectors/python/demo.py       # or:
TRACE_COLLECTOR_SOCK=/tmp/trace.sock node    collectors/node/demo.js          # or:
cd collectors/go && TRACE_COLLECTOR_SOCK=/tmp/trace.sock go run ./demo
# then open the trace in the debugger or web UI
```

Or skip bespoke SDKs entirely: `src/bin/otlp_bridge.rs` is an **OpenTelemetry**
(OTLP/HTTP JSON) receiver, so any OTel-instrumented app in any language feeds the
same tools — point its exporter at `http://localhost:4318`:

```bash
cargo run --bin otlp_bridge -- --db otel.db --port 4318
```

## Next steps (nice-to-haves)

- Parse a tiny query DSL → SQL (e.g., `order_id=5742 and level>=info`).
- Show a **source view** with inline tick marks (needs reading files and indexing (file,line)).
- Add a **span tree** pane (query `spans` table; highlight current).
- Implement true **next/in/out** using span start/end ranges.
- Add **diff mode**: load two DBs, align by (file,line) and show first divergence.
- Support **JSON field search** via `json_extract(fields_json, '$.order_id')` (enable JSON1 in SQLite — bundled build already has it).
- Export to **Parquet** for big runs.
