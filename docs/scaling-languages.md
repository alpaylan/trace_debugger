# Scaling the trace debugger to more languages

Status: design / plan. Nothing here is implemented yet except where noted.

## The core insight

The system already splits cleanly into two halves:

- **Collector** — language-specific. Records events + spans into a SQLite file.
  Today: the Rust `tracing` layer in `src/lib.rs`.
- **Consumers** — language-agnostic. The DAP adapter (`src/bin/trace_dap.rs`) and
  the HTTP server + web UI (`src/bin/server.rs`, `web/`). These read **only** the
  SQLite schema. They contain zero Rust-specific logic.

So supporting language X is not a rewrite — it's "write a collector for X that
produces the same schema." The consumers work unchanged. **The SQLite schema is the
cross-language contract**, and the whole plan is about making that contract explicit
and then feeding it from many producers.

```
 Rust app  ─┐
 Python app ─┼─▶  [ collector ]  ─▶  trace.db (SQLite schema v1)  ─▶  [ DAP adapter ]
 Node app  ─┤                                                       └▶ [ server + web UI ]
 Go app    ─┘        language-specific                any consumer, unchanged
```

## Step 1 — Freeze the schema as a versioned contract  ✅ *implemented*

Done: the canonical DDL lives in [`schema/schema_v1.sql`](../schema/schema_v1.sql)
(embedded by the Rust collector via `SCHEMA_SQL`), documented in
[`schema/README.md`](../schema/README.md). The Rust collector writes a `meta` table
(`schema_version`, `producer`, `source_root`, `created_at`), and both consumers
(server + DAP adapter) version-check via `trace_debugger::read_meta` /
`SCHEMA_VERSION`, warning (non-fatally) on mismatch or on legacy traces with no
`meta` table.

Document `events` and `spans` precisely and add a `meta` table:

| meta key | meaning |
|---|---|
| `schema_version` | integer, starts at `1` |
| `producer` | e.g. `rust/tracing 0.1`, `python/logging`, `otlp-bridge` |
| `source_root` | repo root the `file` paths are relative to (for source resolution) |
| `created_at` | unix nanos |

Contract semantics to nail down (all collectors must obey):

- `ts_ns` — unix nanoseconds, UTC.
- `level` — normalized set: `TRACE | DEBUG | INFO | WARN | ERROR | PRINT`.
- `file` — **repo-relative** path (plus `source_root` in `meta`) so consumers can
  map to a local checkout; may be absolute as a fallback.
- `line` — 1-based.
- `fields_json` — a JSON object; the key `message` is reserved.
- `span_id` — nullable; references `spans.id`.
- `spans.id` — **unique and monotonic** (see the Rust bug we already hit, below).
- `spans.parent_id` — forms the call/span chain the debugger walks.

Consumers should read `meta.schema_version` and refuse/adapt on mismatch.

> Lesson already learned: the first Rust collector derived span ids from
> `map.len()`, which collides as spans close — one trace had **1 span row for 166k
> events**. Unique monotonic ids are a hard requirement in the contract, not an
> implementation detail.

## Step 2 — Collector responsibilities (the SDK contract)

Every collector, in any language, must:

1. Assign **unique, monotonic** span ids; never reuse.
2. Track the **current span per execution context** (thread / async task) to set
   `parent_id` and each event's `span_id`.
3. Emit events with `level, message, file, line, fields, span_id, ts_ns`.
4. Write **without blocking** the app (background writer / queue), WAL, autocommit.
5. Optionally capture "prints" with location (see "Where prints fit").

## Step 3 — Per-language collectors

Each language has an idiomatic hook that already carries most of what we need:

| Language | Events | Spans | Source location |
|---|---|---|---|
| **Rust** (done) | `tracing` layer | `tracing` span tree | `Metadata` file/line |
| **Python** | `logging.Handler` | `contextvars` + decorator/`with` | `record.pathname/lineno` — free |
| **Node/TS** | `pino`/`winston` transport or wrap `console.*` | `AsyncLocalStorage` | parse `new Error().stack` |
| **Go** | `slog.Handler` | `context.Context` | `slog` source PC → `runtime.CallersFrames` |
| **JVM** | Logback/Log4j appender | MDC / scope | stack trace element |

Notably, Python/Go/Node logging frameworks expose file+line for free, so their
collectors are small.

## Step 4 — Two integration architectures  ✅ *decided: B*

Chosen: **B (collector daemon + wire protocol)**. The NDJSON contract is frozen in
[`wire-format-v1.md`](wire-format-v1.md).

**A. Direct SQLite writer per language.** Each SDK opens the SQLite file and writes
rows, like Rust does today.
- + No extra process; simplest to try.
- − Reimplements the writer + a SQLite dependency in every language; multiple
  concurrent writers to one file need coordination.

**B. Collector daemon + wire protocol (recommended).** Apps send events over a
socket (or stdout) as JSON-lines to a single `trace-collector` process that owns the
SQLite file.
- + One writer, one SQLite implementation, one place that solves the hard parts
  (id allocation, WAL, schema versioning). Language SDKs become thin: serialize +
  send. Naturally handles multi-process / distributed apps.
- − A process to run; small serialization cost.

Recommendation: **B**. It de-duplicates the tricky bits and lets the existing Rust
`tracing` layer become just another thin client. Define one JSON-lines event format
as the wire contract (mirrors the schema).

## Step 5 — The big lever: an OpenTelemetry bridge  ✅ *implemented*

Done: `src/bin/otlp_bridge.rs` is an OTLP/HTTP (JSON) receiver (`/v1/traces`,
`/v1/logs`) that maps OTel spans + logs to schema v1 — source location from the
`code.*` attributes, spans/logs correlated by trace/span id. Verified: posted OTLP
traces + logs, and the unchanged DAP adapter reconstructs the call stack. (Scope:
JSON encoding; gRPC/protobuf is a follow-up.)


OpenTelemetry already defines cross-language **spans + logs** with attributes and the
`code.filepath` / `code.lineno` / `code.function` semantic conventions, and every
major language ships an SDK. Build **one** `otlp-to-sqlite` bridge: an OTLP receiver
(gRPC or HTTP) that writes our schema.

Then **any OTel-instrumented app, in any language, feeds the debugger with no bespoke
SDK** — the highest-leverage path to horizontal scale.

Trade-offs: `code.*` attributes aren't always populated; logs↔events and
spans↔spans mapping needs care; sampling; heavier to stand up than a
`logging.Handler`. So offer both tiers:

- **Native lightweight collectors** for a quick, dependency-free start.
- **OTLP bridge** for breadth across an existing observability stack.

## Step 6 — Cross-cutting concerns

- **Source resolution.** `/api/source` and the adapter open local files by path.
  Store repo-relative `file` + `source_root`; add per-language path-mapping config so
  a consumer maps to its local checkout. Critical once producer ≠ consumer machine.
- **Levels.** Map each ecosystem's levels onto the normalized set.
- **Timestamps.** Unify to unix-nanos UTC; note clock skew for distributed traces.
- **IDs across processes.** In arch B the daemon owns id allocation. In arch A, use
  per-process id ranges or UUIDs to avoid collisions in a shared file.
- **Context propagation.** Parent tracking must follow the language's model:
  thread-locals (Rust/JVM), `contextvars` (Python), `AsyncLocalStorage` (Node),
  explicit `context.Context` (Go).

## Step 7 — Proposed repo structure & phasing

```
/schema                # SQL + docs, versioned — the contract
/collectors
  /rust                # existing tracing layer (moved here)
  /python
  /node
  /go
/bridges
  /otlp-sqlite         # OTLP receiver -> schema
/adapter               # trace_dap  (consumer, unchanged)
/server + /web         # axum + web (consumer, unchanged)
```

Phasing:

1. ✅ Extract & document **schema v1** + `meta`; add version checks in the consumers.
2. ✅ Pick the architecture (**B**) and freeze the JSON-lines wire format
   ([`wire-format-v1.md`](wire-format-v1.md)).
3. ✅ Build the `trace-collector` daemon (`src/bin/collector.rs`) and ship the
   **Python** collector (`collectors/python/`). Verified end-to-end: a Python order
   pipeline flows through the daemon into schema v1, and the **unchanged** DAP adapter
   reconstructs its call stack — proving the consumers are language-agnostic.
4. ✅ Add the **OTLP bridge** (`src/bin/otlp_bridge.rs`) for breadth.
5. ✅ **Node** collector (`collectors/node/`, AsyncLocalStorage spans) and **Go**
   collector (`collectors/go/`, context propagation, `runtime.Caller` location).

## Where prints fit

"Capture prints" is a per-language collector feature, and it's a good stress test of
the location contract, because raw prints usually lack source location:

- **Python** — `print` location via `logging`/`inspect`/`sys._getframe`.
- **Node** — parse `new Error().stack`.
- **Go** — `runtime.Caller` / `slog` source.
- **Rust** — `println!` can't get its own location, so a **call-site macro** is
  required. **Implemented:** `tprintln!` / `tprint!` in `src/lib.rs` still write to
  stdout and also record a `PRINT`-level event carrying the caller's file/line (via
  `#[track_caller]`), so prints show up in the stream and honor line breakpoints like
  any event. See `examples/prints.rs`.

Known gap: Rust `PRINT` events currently have `span_id = NULL` (the free-standing
capture path has no handle to the current span), so a print's call stack is a single
frame. Correlating with `tracing::Span::current()` would give prints the full span
stack too — a good follow-up.
