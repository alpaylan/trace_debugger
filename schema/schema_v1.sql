-- Trace Debugger storage schema — version 1.
--
-- This is the cross-language contract. Any collector (Rust `tracing` layer,
-- Python logging handler, an OTLP bridge, …) writes these tables; every consumer
-- (the DAP adapter, the HTTP server, the web UI) reads ONLY this schema and knows
-- nothing about the producing language.
--
-- Keep this file the single source of truth for the table/index structure. The
-- Rust collector embeds it via include_str!; other collectors should apply the
-- equivalent DDL. Connection-level PRAGMAs (journal_mode, synchronous) are a
-- collector concern and intentionally live in code, not here.
--
-- See schema/README.md for column semantics and the meta keys.

-- Key/value run metadata. `schema_version` lets consumers detect mismatches;
-- `source_root` tells them what the (usually relative) `file` paths are relative
-- to, so source lookup can map to a local checkout.
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT
);

-- One row per span (a unit of work / stack frame). `id` MUST be unique and stable
-- for the life of the trace; `parent_id` forms the call chain the debugger walks.
CREATE TABLE IF NOT EXISTS spans (
  id          INTEGER PRIMARY KEY,
  parent_id   INTEGER,
  name        TEXT,
  file        TEXT,
  line        INTEGER,
  module      TEXT,
  fields_json TEXT,
  ts_start_ns INTEGER,
  ts_end_ns   INTEGER
);

-- One row per event (a log record / captured print). `span_id` references the
-- innermost enclosing span (nullable). `level` is a normalized level, including
-- the pseudo-level `PRINT` for captured prints.
CREATE TABLE IF NOT EXISTS events (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  span_id     INTEGER,
  level       TEXT,
  message     TEXT,
  file        TEXT,
  line        INTEGER,
  module      TEXT,
  fields_json TEXT,
  ts_ns       INTEGER
);

CREATE INDEX IF NOT EXISTS idx_events_ts     ON events(ts_ns);
CREATE INDEX IF NOT EXISTS idx_events_loc    ON events(file, line);
CREATE INDEX IF NOT EXISTS idx_spans_parent  ON spans(parent_id);
