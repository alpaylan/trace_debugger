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

2) **Browse (TUI)**:

```bash
cargo run -- trace.db
```

3) **Browse in VSCode (experimental DAP)**

- This repo includes a minimal Debug Adapter server binary that replays traces:

```bash
cargo run --bin trace_dap
```

It speaks the Debug Adapter Protocol over stdio and expects a `launch` request with:

```json
{ "command": "launch", "arguments": { "dbPath": "trace.db" } }
```

To use VSCode’s debugger UI without writing code:

1. Open this workspace in VS Code.
2. Build the adapter once (optional but faster): `cargo build --bin trace_dap`
3. In VS Code, open `vscode/trace-debugger` in the Explorer and press F5 (Run Extension) to launch a Development Host.
4. In the Development Host window, open this same workspace folder and go to Run and Debug → select "Trace: Open trace.db" (provided by the extension).
5. Press Run. The extension will launch `trace_dap` (prefers `target/debug/trace_dap` if present; falls back to `cargo run`), and attach VS Code's debugger UI to your trace.

The adapter supports:
- threads, stackTrace, scopes, variables
- next/stepIn/stepOut
- setBreakpoints (by file:line)
- continue (jumps to next matching breakpoint; terminates if none)

Tip: You can also use the pre-filled `.vscode/launch.json` in the repo root to run "Trace: Open trace.db" once the Development Host is running.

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

Open the URL printed by Vite (usually `http://localhost:5173`) and use:
- Search box to filter events (LIKE on message/fields/level/file)
- Click an event to view details and source (if file path is resolvable)
- Prev/Next buttons to page through results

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

## Next steps (nice-to-haves)
- Parse a tiny query DSL → SQL (e.g., `order_id=5742 and level>=info`).
- Show a **source view** with inline tick marks (needs reading files and indexing (file,line)).
- Add a **span tree** pane (query `spans` table; highlight current).
- Implement true **next/in/out** using span start/end ranges.
- Add **diff mode**: load two DBs, align by (file,line) and show first divergence.
- Support **JSON field search** via `json_extract(fields_json, '$.order_id')` (enable JSON1 in SQLite — bundled build already has it).
- Export to **Parquet** for big runs.
