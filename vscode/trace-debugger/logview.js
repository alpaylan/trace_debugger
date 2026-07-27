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
// command, which relies on the file's core invariant: **log line N is event id N**.
'use strict';
const vscode = require('vscode');
const path = require('path');
const fs = require('fs');

const LOG_SELECTOR = { scheme: 'file', pattern: '**/*.log' };

// ts + 2sp + level(padded) + 2sp + file:line + 2sp + message [+ 2sp + fields]
const LINE_RE = /^(\d{4}-\d{2}-\d{2}T[\d:.]+Z)( +)([A-Z]+)( +)(\S+)( {2,})(.*)$/;
const LEVELS = new Set(['TRACE', 'DEBUG', 'INFO', 'WARN', 'ERROR', 'PRINT']);

/// Parse one line, returning null for anything that isn't a trace log line.
/// Column offsets are cumulative group lengths (the regex spans the whole line).
function parseLine(text) {
  const m = LINE_RE.exec(text);
  if (!m) return null;
  const [, ts, sp1, level, sp2, loc, sp3, rest] = m;
  if (!LEVELS.has(level)) return null;

  const tsStart = 0;
  const levelStart = ts.length + sp1.length;
  const locStart = levelStart + level.length + sp2.length;
  const restStart = locStart + loc.length + sp3.length;

  const locMatch = /^(.+):(\d+)$/.exec(loc);
  const parts = rest.split(/ {2,}/);
  return {
    ts,
    level,
    file: locMatch ? locMatch[1] : null,
    line: locMatch ? parseInt(locMatch[2], 10) : null,
    loc,
    message: parts[0] || '',
    fields: parts.slice(1).join('  '),
    ranges: {
      ts: [tsStart, ts.length],
      level: [levelStart, levelStart + level.length],
      loc: [locStart, locStart + loc.length],
      rest: [restStart, restStart + rest.length],
    },
  };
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
  const buckets = { ts: [], loc: [], fields: [] };
  for (const key of Object.keys(decorations.level)) buckets[key] = [];

  for (const visible of editor.visibleRanges) {
    const from = Math.max(0, visible.start.line - 50);
    const to = Math.min(doc.lineCount - 1, visible.end.line + 50);
    for (let n = from; n <= to; n++) {
      const parsed = parseLine(doc.lineAt(n).text);
      if (!parsed) continue;
      const r = (pair) => new vscode.Range(n, pair[0], n, pair[1]);
      buckets.ts.push(r(parsed.ranges.ts));
      buckets.loc.push(r(parsed.ranges.loc));
      if (buckets[parsed.level]) buckets[parsed.level].push(r(parsed.ranges.level));
      if (parsed.fields) {
        const start = parsed.ranges.rest[1] - parsed.fields.length;
        buckets.fields.push(new vscode.Range(n, start, n, parsed.ranges.rest[1]));
      }
    }
  }
  editor.setDecorations(decorations.ts, buckets.ts);
  editor.setDecorations(decorations.loc, buckets.loc);
  editor.setDecorations(decorations.fields, buckets.fields);
  for (const [level, type] of Object.entries(decorations.level)) {
    editor.setDecorations(type, buckets[level]);
  }
}

function activate(context) {
  // F12 / ctrl-click on a log line -> the source that emitted it.
  context.subscriptions.push(
    vscode.languages.registerDefinitionProvider(LOG_SELECTOR, {
      provideDefinition(doc, position) {
        const parsed = parseLine(doc.lineAt(position.line).text);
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
        const parsed = parseLine(doc.lineAt(position.line).text);
        if (!parsed) return null;
        const md = new vscode.MarkdownString();
        md.appendMarkdown(`**${parsed.level}** &nbsp; ${parsed.message}\n\n`);
        md.appendMarkdown(`\`${parsed.ts}\``);
        if (parsed.file) md.appendMarkdown(` &nbsp;·&nbsp; \`${parsed.loc}\``);
        md.appendMarkdown(`\n\n`);
        if (parsed.fields) md.appendCodeblock(parsed.fields.split(/\s+/).join('\n'), 'properties');
        md.appendMarkdown(`\n_event #${position.line + 1}_`);
        return new vscode.Hover(md);
      },
    })
  );

  // Jump the debug session to the event on this line (line N == event id N).
  context.subscriptions.push(
    vscode.commands.registerCommand('traceDebugger.gotoEventFromLog', async () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor) return;
      const lineNo = editor.selection.active.line;
      if (!parseLine(editor.document.lineAt(lineNo).text)) {
        vscode.window.showWarningMessage('Not a trace log line.');
        return;
      }
      // The jump needs a *running* session — this drives the live debuggee, it
      // doesn't start one. Offer to start it rather than just complaining.
      const session = vscode.debug.activeDebugSession;
      if (!session || session.type !== 'trace') {
        const start = 'Start Debugging';
        const pick = await vscode.window.showWarningMessage(
          'No Trace debug session is running — start one to jump to this event.',
          start
        );
        if (pick === start) await vscode.commands.executeCommand('workbench.action.debug.start');
        return;
      }
      try {
        await session.customRequest('traceGoto', { eventId: lineNo + 1 });
      } catch (e) {
        vscode.window.showErrorMessage(`Could not jump to that event: ${e}`);
      }
    })
  );

  // Keep colouring current as editors, scrolling, and content change.
  const refresh = () => decorate(vscode.window.activeTextEditor);
  context.subscriptions.push(
    vscode.window.onDidChangeActiveTextEditor(refresh),
    vscode.window.onDidChangeTextEditorVisibleRanges((e) => decorate(e.textEditor)),
    vscode.workspace.onDidChangeTextDocument((e) => {
      const editor = vscode.window.activeTextEditor;
      if (editor && e.document === editor.document) decorate(editor);
    })
  );
  refresh();
}

module.exports = { activate, parseLine };
