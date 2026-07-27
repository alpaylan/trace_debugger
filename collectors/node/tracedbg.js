// A thin Node.js collector for the trace debugger. Emits the NDJSON wire format
// (docs/wire-format-v1.md) to the trace-collector daemon over a Unix socket (or
// stdout). Spans use AsyncLocalStorage for parent tracking; events/prints capture
// the caller's file:line from the stack.
//
//   const t = require('./tracedbg');
//   t.init(process.env.TRACE_COLLECTOR_SOCK);
//   t.span('work', () => t.event('INFO', 'hello', { n: 1 }));
'use strict';
const net = require('net');
const path = require('path');
const fs = require('fs');
const { AsyncLocalStorage } = require('async_hooks');

const als = new AsyncLocalStorage();
let _counter = 0;
let _out = null;
let _sourceRoot = process.cwd();

// Wall-clock nanoseconds, monotonic within the process. int64 exceeds JS's safe
// integer range, so timestamps are sent as decimal strings.
const _base = BigInt(Date.now()) * 1_000_000n - process.hrtime.bigint();
const nowNs = () => (_base + process.hrtime.bigint()).toString();

const nextId = () => ++_counter;

function relpath(file) {
  try {
    return path.relative(_sourceRoot, file);
  } catch {
    return file;
  }
}

function send(obj) {
  if (!_out) return;
  try {
    _out.write(JSON.stringify(obj) + '\n');
  } catch {
    /* best-effort */
  }
}

// (file, line) of the frame `skip` levels above locOf's own frame.
function locOf(skip) {
  const stack = (new Error().stack || '').split('\n').slice(1); // drop "Error"
  const frame = stack[skip] || '';
  let m = frame.match(/\(([^()]+):(\d+):(\d+)\)\s*$/) || frame.match(/at\s+(.+):(\d+):(\d+)\s*$/);
  if (!m) return [null, null];
  return [relpath(m[1].replace(/^file:\/\//, '')), parseInt(m[2], 10)];
}

function init(dest, opts = {}) {
  const producer = opts.producer || 'node/0.1';
  if (opts.sourceRoot) _sourceRoot = opts.sourceRoot;
  if (dest && fs.existsSync(dest)) {
    _out = net.createConnection(dest);
    _out.on('error', () => {});
  } else {
    _out = process.stdout;
  }
  send({ t: 'hello', schema_version: 1, producer, source_root: _sourceRoot });
}

// Run `fn` inside a new span. Location defaults to the call site of span().
// Handles sync and async `fn` (the span closes when a returned promise settles).
function span(name, fn, fields = {}) {
  const id = nextId();
  const parent = als.getStore() ?? null;
  const [file, line] = locOf(2);
  send({ t: 'span_open', span: id, parent, name, file, line, module: null, fields, ts: nowNs() });
  const close = () => send({ t: 'span_close', span: id, ts: nowNs() });
  try {
    const r = als.run(id, fn);
    if (r && typeof r.then === 'function') return r.finally(close);
    close();
    return r;
  } catch (e) {
    close();
    throw e;
  }
}

// Map common logger level names onto the schema's normalized set, so Node events
// compare equal to the other collectors' (the schema declares `level` normalized).
const LEVELS = {
  TRACE: 'TRACE', VERBOSE: 'TRACE',
  DEBUG: 'DEBUG',
  INFO: 'INFO', LOG: 'INFO',
  WARN: 'WARN', WARNING: 'WARN',
  ERROR: 'ERROR', ERR: 'ERROR', FATAL: 'ERROR',
  PRINT: 'PRINT',
};
const normalizeLevel = (level) => LEVELS[String(level).toUpperCase()] || 'INFO';

function event(level, message, fields = {}) {
  const [file, line] = locOf(2);
  send({ t: 'event', span: als.getStore() ?? null, level: normalizeLevel(level), message, file, line, module: null, fields, ts: nowNs() });
}

// Like console.log, but also recorded as a breakpointable PRINT event.
function tprint(...args) {
  const msg = args.map(String).join(' ');
  console.log(msg);
  const [file, line] = locOf(2);
  send({ t: 'event', span: als.getStore() ?? null, level: 'PRINT', message: msg, file, line, module: null, fields: {}, ts: nowNs() });
}

// Flush and close the socket (resolves when drained). Call before exit.
function close() {
  return new Promise((resolve) => {
    if (_out && _out !== process.stdout) _out.end(resolve);
    else resolve();
  });
}

module.exports = { init, span, event, tprint, close };
