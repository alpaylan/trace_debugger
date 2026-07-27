# Storage schema (the cross-language contract)

Every collector writes this SQLite schema; every consumer (DAP adapter, HTTP
server, web UI) reads only this schema. The current version is **1**
(`schema/schema_v1.sql`). See [`../docs/scaling-languages.md`](../docs/scaling-languages.md)
for how this contract enables multi-language support.

## Versioning

`meta.schema_version` records the version a database was written with. Consumers
compare it against the version they support and warn on mismatch. A database with
**no `meta` table** is treated as a pre-versioning "legacy" trace and read on a
best-effort basis (this keeps older `trace.db` files working).

In Rust the version constant is `trace_debugger::SCHEMA_VERSION`, and the DDL is
`trace_debugger::SCHEMA_SQL` (embedded from `schema_v1.sql`).

## `meta` (key/value)

| key | meaning |
|---|---|
| `schema_version` | integer as text, e.g. `"1"` |
| `producer` | what wrote it, e.g. `rust-tracing/0.1.0` |
| `source_root` | directory the `file` paths are relative to (for source lookup) |
| `created_at` | unix nanoseconds when the trace was initialized |

## `events` — log records and captured prints

| column | type | notes |
|---|---|---|
| `id` | INTEGER PK | autoincrement |
| `span_id` | INTEGER? | innermost enclosing span id; nullable |
| `level` | TEXT | `TRACE` / `DEBUG` / `INFO` / `WARN` / `ERROR` / `PRINT` |
| `message` | TEXT | human-readable message |
| `file` | TEXT? | source path, relative to `meta.source_root` (may be absolute) |
| `line` | INTEGER? | 1-based |
| `module` | TEXT? | module / logger name |
| `fields_json` | TEXT | JSON **object**; the key `message` is reserved |
| `ts_ns` | INTEGER | unix nanoseconds, UTC |

## `spans` — units of work / stack frames

| column | type | notes |
|---|---|---|
| `id` | INTEGER PK | **must be unique and stable** for the trace |
| `parent_id` | INTEGER? | enclosing span; `NULL` at a root — forms the call chain |
| `name` | TEXT | span name (e.g. the function) |
| `file` | TEXT? | where the span was created; relative to `source_root` |
| `line` | INTEGER? | 1-based |
| `module` | TEXT? | module path |
| `fields_json` | TEXT | JSON object of span attributes |
| `ts_start_ns` | INTEGER? | unix nanoseconds at span open |
| `ts_end_ns` | INTEGER? | unix nanoseconds at span close; `NULL` while open |

## Collector requirements

1. Span `id`s are **unique and monotonic** — never reuse (deriving from a live-span
   count collides as spans close).
2. Track the current span per execution context to set `parent_id` and `span_id`.
3. Write off the hot path (background queue), WAL, autocommit.
4. Apply `schema_v1.sql` and populate `meta`.

Search acceleration (the FTS5 index) is **not** part of this contract — it is a
consumer-side index the server builds on demand.
