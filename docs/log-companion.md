# The companion `.log` file

Every writer — the Rust capture layer, the collector daemon, and the OTLP bridge —
emits a plain-text `trace.log` **beside** `trace.db`, in the same step as the
database insert. Two artifacts, one write path, so they can never drift.

```
app ──▶ writer ──┬──▶ trace.db    structured: spans, fields, stepping
                 └──▶ trace.log   text: greppable, tailable, editor-native
```

## The join

> **Each record begins with its event id in `trace.db`.**

That id is the join between the two files, and it's what lets an editor treat the
log as *the document* while the database backs the richer views. On open, the log
is **rebuilt from the database**, then appended to, so reopening an existing trace
(a second collector run) stays in step instead of double-writing. Records are
flushed as they're written, so the log can be tailed live (`tail -f trace.log`)
while the program runs.

An earlier version instead relied on "line N is event id N". That forced every
record onto one line, so multi-line output — a rendered board, a pretty-printed
struct, a stack trace — had to be escaped into an unreadable blob or summarised
away. A log that hides what was printed isn't much of a log, so the id moved into
the text.

## Record format

```
27    2026-07-22T12:04:33.441Z  WARN   examples/demo.rs:38  gateway declined  code=insufficient_funds
└id┘  └── UTC, ms precision ─┘  └lvl┘  └── file:line ────┘  └── message ──┘  └── fields k=v ──┘
```

A record prints its full text. When the program printed multiple lines, the rest
follow indented and carry no id:

```
28    2026-07-22T12:04:33.442Z  PRINT  src/board.rs:685  positive_rays(Northeast):
        8 . . . . . . . .
        7 . . . . . . . .
```

Fields are separated by two spaces. `file:line` is `-` when the event has no
location. `level` is the normalized set (`TRACE`/`DEBUG`/`INFO`/`WARN`/`ERROR`/
`PRINT`). Paths are shown relative to the trace's `source_root` — the database
stores them absolute, so tools are self-contained while the log stays readable.

## What it enables

Because the location is *in the text*, most editor features need no database access
at all:

| Feature | Source | Status |
|---|---|---|
| go-to-source (F12) | parse `file:line` from the line | ✅ |
| color by level | parse the level token | ✅ |
| hover: level, time, fields | the line itself | ✅ |
| "debug from here" | DAP `traceGoto` with the record's event id | ✅ |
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
variables, and current line all follow. The extension reads the id from the record
the cursor is in — including from inside a multi-line message.

**No session needed to start.** Because a log and its database are siblings
(`demo.log` ↔ `demo.db`), jumping with nothing running starts a session on that
exact trace — no launch configuration required. Disable with
`traceDebugger.autoStartFromLog`. If a session is already replaying a *different*
database, the jump asks first rather than landing on the wrong event (ids are
per-database).

## Path

`trace.db` → `trace.log` (the database path with its extension replaced). Generated
logs are gitignored.

## The Debug Console

While a session is live, each record's text is replayed into VS Code's Debug
Console — `stdout`/`stderr` by level, with a clickable source link. This is where
multi-line output renders with its line breaks intact, since stack frame names and
variable values are single-line in the UI.

The console shows what the program had printed **at the current point**, not a
history of where you have been. Stepping forward emits the records just passed
over (continuing over fifty prints all fifty, as a real run would); stepping
backwards has to *remove* output, which DAP cannot express — `output` is
append-only and there is no clear request. So the adapter emits a
`traceConsoleReset` event, and the extension clears the console and asks for
`traceReplayOutput`, which replays the run up to the new position (capped at the
most recent 500 records). A client that ignores the event keeps its previous
text rather than duplicating anything.

## Where the session is

While a session is live, the record it is stopped on is highlighted in the log —
the whole record, including the lines of a multi-line message — and scrolled into
view, the way an editor marks the current line in a source file. So the log tracks
the debugger, and the jump command drives it back: the two directions of the same
link.

The adapter reports the position as `traceEventId` on each `stopped` event (DAP
allows extra properties on an event body, and clients that don't know the field
ignore it), so no extra round trip is needed. The extension binary-searches the
log for that id, which keeps it cheap on a long trace.
