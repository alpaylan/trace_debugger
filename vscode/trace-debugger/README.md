# Trace Debugger (VS Code)

Replay `tracing` traces recorded to SQLite through VS Code's debugger UI. Registers
the `trace` debug type and launches the `trace_dap` adapter binary from this repo.

## Usage

1. Build the adapter: `cargo build --bin trace_dap`.
2. Add a launch configuration:

   ```json
   {
     "type": "trace",
     "request": "launch",
     "name": "Trace: Open trace.db",
     "dbPath": "${workspaceFolder}/trace.db",
     "cwd": "${workspaceFolder}"
   }
   ```

3. Run it from **Run and Debug**. Step through recorded events; the call stack is
   reconstructed from each event's span chain.

## Settings

- `traceDebugger.adapterPath` — path to the `trace_dap` binary. If empty, uses
  `target/debug/trace_dap`, falling back to `cargo run --bin trace_dap`.
- `traceDebugger.log` / `traceDebugger.logFile` — adapter logging.
