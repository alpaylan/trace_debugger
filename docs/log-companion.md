# The companion `.log` file

Every writer — the Rust capture layer, the collector daemon, and the OTLP bridge —
emits a plain-text `trace.log` **beside** `trace.db`, in the same step as the
database insert. Two artifacts, one write path, so they can never drift.

```
app ──▶ writer ──┬──▶ trace.db    structured: spans, fields, stepping
                 └──▶ trace.log   text: greppable, tailable, editor-native
```

## The invariant

> **Line N of `trace.log` is event id N in `trace.db`.**

That single positional mapping is the join between the two, and it's what lets an
editor treat the log as *the document* while the database backs the richer views.
Two rules keep it true:

- A line never contains a newline — `\n`/`\r` inside a message or field value are
  escaped, so one event is always exactly one line.
- On open, the log is **rebuilt from the database**, then appended to. Reopening an
  existing trace (a second collector run) therefore stays in step instead of
  double-writing or starting over.

Lines are flushed as they're written, so the log can be tailed live
(`tail -f trace.log`) while the program runs.

## Line format

```
2026-07-22T12:04:33.441Z  WARN   examples/demo.rs:38  gateway declined  code=insufficient_funds
└── UTC, ms precision ──┘  └lvl┘  └── file:line ────┘  └── message ──┘  └── fields k=v ──┘
```

Fields are separated by two spaces. `file:line` is absent as `-` when the event has
no location. `level` is the normalized set (`TRACE`/`DEBUG`/`INFO`/`WARN`/`ERROR`/
`PRINT`).

## What it enables

Because the location is *in the text*, most editor features need no database access
at all:

| Feature | Source | Status |
|---|---|---|
| go-to-source (F12) | parse `file:line` from the line | ✅ |
| color by level | parse the level token | ✅ |
| hover: level, time, fields | the line itself | ✅ |
| "debug from here" | DAP `traceGoto`, event id = line number | ✅ |
| find / regex | the editor's own search | ✅ (built in) |
| outline / folding: span tree | database | planned |

The VS Code side lives in `vscode/trace-debugger/logview.js`. It registers against a
plain `**/*.log` pattern rather than contributing a language, so it never hijacks
other log files — every provider no-ops on a line that isn't ours.

`traceGoto` is a custom (non-DAP) request the adapter accepts:

```jsonc
{ "command": "traceGoto", "arguments": { "eventId": 26 } }
```

It moves the session to that event and emits `stopped`, so the call stack,
variables, and current line all follow. With line N == event id N, "jump the
debugger to this log line" is just the cursor's line number.

**No session needed to start.** Because a log and its database are siblings
(`demo.log` ↔ `demo.db`), jumping with nothing running starts a session on that
exact trace — no launch configuration required. Disable with
`traceDebugger.autoStartFromLog`. If a session is already replaying a *different*
database, the jump asks first rather than landing on the wrong event (ids are
per-database).

## Path

`trace.db` → `trace.log` (the database path with its extension replaced). Generated
logs are gitignored.
