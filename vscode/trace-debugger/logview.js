// Editor features for the companion `trace.log`, in the spirit of a language
// server over log files: go-to-source, level colouring, hover, and a jump into
// the debug session.
//
// These are registered against a plain `**/*.log` pattern rather than a
// contributed language, so they never hijack other log files — every provider
// no-ops on a line that isn't ours.
//
// The location lives in the text, so go-to-source and colouring need no database
// access at all. The one thing that does connect back to the trace is the jump
// command, which uses the **event id** each record line begins with. A record's
// message may span lines, so a cursor on a continuation line resolves to the
// nearest record line above it.
'use strict';
const vscode = require('vscode');
const path = require('path');
const fs = require('fs');

const LOG_SELECTOR = { scheme: 'file', pattern: '**/*.log' };

// id + ts + 2sp + level(padded) + 2sp + file:line + 2sp + message [+ 2sp + fields]
// A record's message may span lines; continuation lines are indented and carry
// no id, so the event id is read from the line rather than its position.
const LINE_RE = /^(\d+)( +)(\d{4}-\d{2}-\d{2}T[\d:.]+Z)( +)([A-Z]+)( +)(\S+)( {2,})(.*)$/;
const LEVELS = new Set(['TRACE', 'DEBUG', 'INFO', 'WARN', 'ERROR', 'PRINT']);

/// Parse one line, returning null for anything that isn't a trace event line
/// (including a continuation line, which belongs to the event above it).
/// Column offsets are cumulative group lengths (the regex spans the whole line).
function parseLine(text) {
  const m = LINE_RE.exec(text);
  if (!m) return null;
  const [, id, sp0, ts, sp1, level, sp2, loc, sp3, rest] = m;
  if (!LEVELS.has(level)) return null;

  const tsStart = id.length + sp0.length;
  const levelStart = tsStart + ts.length + sp1.length;
  const locStart = levelStart + level.length + sp2.length;
  const restStart = locStart + loc.length + sp3.length;

  const locMatch = /^(.+):(\d+)$/.exec(loc);
  const parts = rest.split(/ {2,}/);
  return {
    id: parseInt(id, 10),
    ts,
    level,
    file: locMatch ? locMatch[1] : null,
    line: locMatch ? parseInt(locMatch[2], 10) : null,
    loc,
    message: parts[0] || '',
    fields: parts.slice(1).join('  '),
    ranges: {
      id: [0, id.length],
      ts: [tsStart, tsStart + ts.length],
      level: [levelStart, levelStart + level.length],
      loc: [locStart, locStart + loc.length],
      rest: [restStart, restStart + rest.length],
    },
  };
}

/// The event a line belongs to: the line itself, or the nearest event line above
/// it when the cursor sits on a continuation line (inside a printed board, say).
function eventAt(doc, lineNo) {
  for (let n = lineNo; n >= 0 && n > lineNo - 500; n--) {
    const parsed = parseLine(doc.lineAt(n).text);
    if (parsed) return parsed;
  }
  return null;
}

/// Resolve a logged (usually repo-relative) path against the workspace.
function resolveFile(doc, file) {
  if (!file) return null;
  if (path.isAbsolute(file)) return fs.existsSync(file) ? file : null;
  const folder = vscode.workspace.getWorkspaceFolder(doc.uri);
  const roots = [];
  if (folder) roots.push(folder.uri.fsPath);
  for (const f of vscode.workspace.workspaceFolders || []) roots.push(f.uri.fsPath);
  // A log usually sits at the root it was recorded from; try beside it too.
  roots.push(path.dirname(doc.uri.fsPath));
  for (const root of roots) {
    const candidate = path.join(root, file);
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

// ---------------------------------------------------------------------------
// Colouring. Decorations (rather than semantic tokens) because log levels aren't
// a semantic token type — and ThemeColor keeps it correct in light and dark.
// ---------------------------------------------------------------------------
const dim = () => vscode.window.createTextEditorDecorationType({
  color: new vscode.ThemeColor('descriptionForeground'),
});
const decorations = {
  id: dim(),
  ts: dim(),
  fields: dim(),
  loc: vscode.window.createTextEditorDecorationType({
    color: new vscode.ThemeColor('textLink.foreground'),
  }),
  level: {
    TRACE: vscode.window.createTextEditorDecorationType({ color: new vscode.ThemeColor('descriptionForeground') }),
    DEBUG: vscode.window.createTextEditorDecorationType({ color: new vscode.ThemeColor('descriptionForeground') }),
    INFO: vscode.window.createTextEditorDecorationType({ color: new vscode.ThemeColor('editorInfo.foreground') }),
    WARN: vscode.window.createTextEditorDecorationType({ color: new vscode.ThemeColor('editorWarning.foreground'), fontWeight: 'bold' }),
    ERROR: vscode.window.createTextEditorDecorationType({ color: new vscode.ThemeColor('editorError.foreground'), fontWeight: 'bold' }),
    PRINT: vscode.window.createTextEditorDecorationType({ color: new vscode.ThemeColor('terminal.ansiGreen') }),
  },
};

/// Decorate only what's on screen — trace logs get large.
function decorate(editor) {
  if (!editor || !editor.document.fileName.endsWith('.log')) return;
  const doc = editor.document;
  const buckets = { id: [], ts: [], loc: [], fields: [] };
  for (const key of Object.keys(decorations.level)) buckets[key] = [];

  for (const visible of editor.visibleRanges) {
    const from = Math.max(0, visible.start.line - 50);
    const to = Math.min(doc.lineCount - 1, visible.end.line + 50);
    for (let n = from; n <= to; n++) {
      const parsed = parseLine(doc.lineAt(n).text);
      if (!parsed) continue;
      const r = (pair) => new vscode.Range(n, pair[0], n, pair[1]);
      buckets.id.push(r(parsed.ranges.id));
      buckets.ts.push(r(parsed.ranges.ts));
      buckets.loc.push(r(parsed.ranges.loc));
      if (buckets[parsed.level]) buckets[parsed.level].push(r(parsed.ranges.level));
      if (parsed.fields) {
        const start = parsed.ranges.rest[1] - parsed.fields.length;
        buckets.fields.push(new vscode.Range(n, start, n, parsed.ranges.rest[1]));
      }
    }
  }
  editor.setDecorations(decorations.id, buckets.id);
  editor.setDecorations(decorations.ts, buckets.ts);
  editor.setDecorations(decorations.loc, buckets.loc);
  editor.setDecorations(decorations.fields, buckets.fields);
  for (const [level, type] of Object.entries(decorations.level)) {
    editor.setDecorations(type, buckets[level]);
  }
}

/// The database a log belongs to: `demo.log` -> `demo.db` (the writers derive the
/// log path from the database path the same way).
function siblingDb(logUri) {
  const db = logUri.fsPath.replace(/\.log$/, '.db');
  return fs.existsSync(db) ? db : null;
}

// ---------------------------------------------------------------------------
// Where the session is, shown in the log
//
// The log is the document, so the debugger's position belongs in it — the same
// way an editor marks the current line in a source file. Reported by the adapter
// on every stop (`traceEventId` on the stopped event), so no round trip.
// ---------------------------------------------------------------------------
const currentRecordDecoration = vscode.window.createTextEditorDecorationType({
  isWholeLine: true,
  backgroundColor: new vscode.ThemeColor('editor.stackFrameHighlightBackground'),
  overviewRulerColor: new vscode.ThemeColor('editor.stackFrameHighlightBackground'),
  overviewRulerLane: vscode.OverviewRulerLane.Full,
});

/// { id, dbPath } of the record the debug session is stopped on, or null.
let currentEvent = null;

/// Line of the record with this id. Records appear in ascending id order, so
/// binary search — a trace's log can be very long, and a record can span lines,
/// so each probe walks back to the record line it belongs to.
function findRecordLine(doc, id) {
  let lo = 0;
  let hi = doc.lineCount - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    let n = mid;
    let parsed = null;
    while (n >= 0 && !(parsed = parseLine(doc.lineAt(n).text))) n--;
    if (!parsed) {
      lo = mid + 1;
      continue;
    }
    if (parsed.id === id) return n;
    if (parsed.id < id) lo = mid + 1;
    else hi = n - 1;
  }
  return -1;
}

/// Last line of the record starting at `start` (its indented continuation lines).
function recordEnd(doc, start) {
  let end = start;
  while (end + 1 < doc.lineCount) {
    const next = doc.lineAt(end + 1);
    if (parseLine(next.text) || next.text.trim() === '') break;
    end++;
  }
  return end;
}

function highlightCurrent(editor, { reveal = false } = {}) {
  if (!editor || !editor.document.fileName.endsWith('.log')) return;
  const clear = () => editor.setDecorations(currentRecordDecoration, []);
  if (!currentEvent) return clear();

  // Only mark the log belonging to the trace being replayed.
  const db = siblingDb(editor.document.uri);
  if (!db || (currentEvent.dbPath && path.resolve(db) !== path.resolve(currentEvent.dbPath))) {
    return clear();
  }
  const line = findRecordLine(editor.document, currentEvent.id);
  if (line < 0) return clear();

  const end = recordEnd(editor.document, line);
  editor.setDecorations(currentRecordDecoration, [
    new vscode.Range(line, 0, end, editor.document.lineAt(end).text.length),
  ]);
  if (reveal) {
    editor.revealRange(
      new vscode.Range(line, 0, end, 0),
      vscode.TextEditorRevealType.InCenterIfOutsideViewport
    );
  }
}

/// Called when the session stops (or ends, with null).
function setCurrentEvent(event) {
  currentEvent = event;
  for (const editor of vscode.window.visibleTextEditors) {
    highlightCurrent(editor, { reveal: true });
  }
}

/// Get a running trace session, starting one on the log's own database if there
/// isn't one. Returns null if we can't (no sibling database, or start failed).
async function ensureSession(doc) {
  const active = vscode.debug.activeDebugSession;
  const dbPath = siblingDb(doc.uri);

  if (active && active.type === 'trace') {
    // Guard against jumping in a session that's replaying a *different* trace:
    // event ids are per-database, so that would silently land on the wrong event.
    const sessionDb = active.configuration && active.configuration.dbPath;
    if (dbPath && sessionDb && path.resolve(sessionDb) !== path.resolve(dbPath)) {
      const restart = 'Debug This Trace';
      const pick = await vscode.window.showWarningMessage(
        `The running session is replaying ${path.basename(sessionDb)}, but this log is ${path.basename(dbPath)}.`,
        restart
      );
      if (pick !== restart) return null;
      await vscode.debug.stopDebugging(active);
    } else {
      return active;
    }
  }

  if (!vscode.workspace.getConfiguration('traceDebugger').get('autoStartFromLog', true)) {
    return null;
  }
  if (!dbPath) {
    vscode.window.showWarningMessage(
      `No trace database beside this log (expected ${path.basename(doc.uri.fsPath).replace(/\.log$/, '.db')}).`
    );
    return null;
  }

  const folder = vscode.workspace.getWorkspaceFolder(doc.uri);
  const cwd = folder ? folder.uri.fsPath : path.dirname(dbPath);
  const started = await vscode.debug.startDebugging(folder, {
    type: 'trace',
    request: 'launch',
    name: `Trace: ${path.basename(dbPath)}`,
    dbPath,
    cwd,
  });
  if (!started) return null;

  // startDebugging resolves once the session is starting; wait for it to appear.
  for (let i = 0; i < 40; i++) {
    const s = vscode.debug.activeDebugSession;
    if (s && s.type === 'trace') return s;
    await new Promise((r) => setTimeout(r, 50));
  }
  return null;
}

/// Ask the adapter to move to an event. A freshly started session may not have
/// finished configuring, so retry briefly rather than failing the first attempt.
async function jumpTo(session, eventId) {
  let lastErr;
  for (let i = 0; i < 20; i++) {
    try {
      await session.customRequest('traceGoto', { eventId });
      return true;
    } catch (e) {
      lastErr = e;
      await new Promise((r) => setTimeout(r, 100));
    }
  }
  vscode.window.showErrorMessage(`Could not jump to event ${eventId}: ${lastErr}`);
  return false;
}

function activate(context) {
  // F12 / ctrl-click on a log line -> the source that emitted it.
  context.subscriptions.push(
    vscode.languages.registerDefinitionProvider(LOG_SELECTOR, {
      provideDefinition(doc, position) {
        const parsed = eventAt(doc, position.line);
        if (!parsed || !parsed.file) return null;
        const target = resolveFile(doc, parsed.file);
        if (!target) return null;
        const line = Math.max(0, (parsed.line || 1) - 1);
        return new vscode.Location(vscode.Uri.file(target), new vscode.Position(line, 0));
      },
    })
  );

  // Hover: the record, laid out.
  context.subscriptions.push(
    vscode.languages.registerHoverProvider(LOG_SELECTOR, {
      provideHover(doc, position) {
        const parsed = eventAt(doc, position.line);
        if (!parsed) return null;
        const md = new vscode.MarkdownString();
        md.appendMarkdown(`**${parsed.level}** &nbsp; ${parsed.message}\n\n`);
        md.appendMarkdown(`\`${parsed.ts}\``);
        if (parsed.file) md.appendMarkdown(` &nbsp;·&nbsp; \`${parsed.loc}\``);
        md.appendMarkdown(`\n\n`);
        if (parsed.fields) md.appendCodeblock(parsed.fields.split(/\s+/).join('\n'), 'properties');
        md.appendMarkdown(`\n_event #${parsed.id}_`);
        return new vscode.Hover(md);
      },
    })
  );

  // Jump the debug session to the event on this line (line N == event id N).
  context.subscriptions.push(
    vscode.commands.registerCommand('traceDebugger.gotoEventFromLog', async () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor) return;
      const event = eventAt(editor.document, editor.selection.active.line);
      if (!event) {
        vscode.window.showWarningMessage('Not a trace log line.');
        return;
      }
      // No session? Start one on this log's own database — the log and the
      // database are siblings, so we know exactly which trace to replay.
      const session = await ensureSession(editor.document);
      if (!session) return;
      await jumpTo(session, event.id);
    })
  );

  // Keep colouring current as editors, scrolling, and content change.
  const refresh = () => {
    const editor = vscode.window.activeTextEditor;
    decorate(editor);
    highlightCurrent(editor);
  };
  context.subscriptions.push(
    vscode.window.onDidChangeActiveTextEditor(refresh),
    vscode.window.onDidChangeTextEditorVisibleRanges((e) => {
      decorate(e.textEditor);
      highlightCurrent(e.textEditor);
    }),
    // Opening the log after stepping should still show where the session is.
    vscode.window.onDidChangeVisibleTextEditors((editors) => {
      for (const editor of editors) {
        decorate(editor);
        highlightCurrent(editor);
      }
    }),
    vscode.debug.onDidTerminateDebugSession(() => setCurrentEvent(null)),
    vscode.workspace.onDidChangeTextDocument((e) => {
      const editor = vscode.window.activeTextEditor;
      if (editor && e.document === editor.document) decorate(editor);
    })
  );
  refresh();
}

module.exports = { activate, parseLine, eventAt, setCurrentEvent };
