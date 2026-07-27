# Collector wire format — version 1

This is the contract between a **language SDK** and the **collector daemon** (the
architecture chosen in [`scaling-languages.md`](scaling-languages.md), option B).
SDKs stay thin — serialize and send — while one daemon owns the SQLite file and all
the tricky parts (global id allocation, WAL, schema versioning). The daemon writes
the [storage schema](../schema/README.md); consumers are unchanged.

```
 app + SDK  ──NDJSON──▶  trace-collector daemon  ──▶  trace.db (schema v1)  ──▶  consumers
 (any lang)   (this doc)     (one SQLite writer)
```

## Transport

- **Newline-delimited JSON (NDJSON):** exactly one JSON object per line, UTF-8, `\n`
  terminated. No framing headers.
- **Stream:** a Unix domain socket (default, e.g. `$TRACE_COLLECTOR_SOCK`) or the
  daemon's stdin, so `my-app | trace-collector --db trace.db` works. Multiple
  concurrent connections are allowed (multi-process / distributed apps).
- Each connection is one **session**.

## Messages

Every object has a string discriminator `t`. Unknown `t` values MUST be ignored
(forward compatibility). Timestamps are unix **nanoseconds, UTC** (`ts`) — a JSON
number, or a **decimal string** when the value exceeds the language's safe integer
range (JS, and OTLP/JSON, use strings). Span ids
(`span`, `parent`) are **session-local** unsigned integers assigned by the SDK — a
per-process monotonic counter is enough; the daemon makes them globally unique.

**`hello`** — first line of every session:
```json
{"t":"hello","schema_version":1,"producer":"python-logging/0.1","source_root":"/abs/repo"}
```

**`span_open`** — a unit of work begins:
```json
{"t":"span_open","span":7,"parent":3,"name":"charge","file":"app/pay.py","line":42,
 "module":"app.pay","fields":{"order":3},"ts":1737590400000000000}
```
`parent` is `null` at a root. `file`/`line`/`module` may be `null`.

**`span_close`** — the span ends:
```json
{"t":"span_close","span":7,"ts":1737590400090000000}
```

**`event`** — a log record or captured print:
```json
{"t":"event","span":7,"level":"WARN","message":"gateway declined",
 "file":"app/pay.py","line":48,"module":"app.pay","fields":{"code":"insufficient_funds"},
 "ts":1737590400050000000}
```
`span` is `null` outside any span. `level` is one of
`TRACE | DEBUG | INFO | WARN | ERROR | PRINT`.

## Daemon responsibilities

1. **Handshake:** require `hello` first; record `producer`/`source_root` and reject a
   `schema_version` it doesn't support.
2. **Global id remapping:** keep a per-session map `local span id → global id` (one
   monotonic global counter across all sessions). This is why an SDK only needs
   per-process-unique ids, and why several processes can write one database safely.
   `span_open.parent` is resolved through the same session map.
3. **Write the schema:** `span_open`/`span_close` → `spans`; `event` → `events`;
   `hello` → `meta`. WAL, off the hot path.
4. **Be forgiving:** skip malformed lines (log a count), ignore unknown `t`, tolerate
   a `span_close` with no matching `span_open`.

## Backpressure

The SDK must not slow the app. Use a **bounded** outbound buffer with drop-oldest on
overflow, and periodically emit a synthetic event recording the dropped count (so loss
is visible, never silent) — mirroring the Rust collector's bounded channel.

## Versioning

`hello.schema_version` ties a session to a [storage schema](../schema/README.md)
version. This wire format is **v1**; additive fields are allowed within v1 (consumers
ignore unknown keys), breaking changes bump the version.

## Worked example (one order)

```
{"t":"hello","schema_version":1,"producer":"rust-tracing/0.1.0","source_root":"/repo"}
{"t":"span_open","span":1,"parent":null,"name":"process_order","file":"examples/demo.rs","line":63,"fields":{"order":3},"ts":1000}
{"t":"event","span":1,"level":"INFO","message":"received order","file":"examples/demo.rs","line":65,"fields":{},"ts":1100}
{"t":"span_open","span":2,"parent":1,"name":"charge","file":"examples/demo.rs","line":44,"fields":{"order":3},"ts":1200}
{"t":"event","span":2,"level":"WARN","message":"gateway declined","file":"examples/demo.rs","line":38,"fields":{"code":"insufficient_funds"},"ts":1300}
{"t":"span_close","span":2,"ts":1400}
{"t":"span_close","span":1,"ts":1500}
```
