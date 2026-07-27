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

| Feature | Source |
|---|---|
| go-to-source (F12) | parse `file:line` from the line |
| color by level | parse the level token |
| find / regex | the editor's own search |
| hover: full fields, span | database, by event id = line number |
| outline / folding: span tree | database |
| "debug from here" | DAP `traceGoto` with event id = line number |

## Path

`trace.db` → `trace.log` (the database path with its extension replaced). Generated
logs are gitignored.
