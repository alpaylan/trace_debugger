// Minimal VS Code extension: registers the `trace` debug type and points it at
// the `trace_dap` adapter binary. Plain JS on purpose — no build/compile step.
const vscode = require('vscode');
const path = require('path');
const fs = require('fs');
const os = require('os');
const logview = require('./logview');

/// Locate the `trace_dap` binary. The adapter usually lives outside the project
/// being debugged — that's the point, any project can be traced — so looking only
/// in the workspace's own target/ directory fails everywhere except the
/// trace_debugger checkout itself.
function findAdapter(root, configured) {
  const exe = process.platform === 'win32' ? 'trace_dap.exe' : 'trace_dap';
  const candidates = [];
  if (configured) candidates.push(configured);
  candidates.push(path.join(root, 'target', 'debug', exe));
  candidates.push(path.join(root, 'target', 'release', exe));
  // `cargo install` location. Checked explicitly because a GUI-launched VS Code
  // does not inherit the shell PATH that would normally include it.
  candidates.push(path.join(os.homedir(), '.cargo', 'bin', exe));
  for (const dir of (process.env.PATH || '').split(path.delimiter)) {
    if (dir) candidates.push(path.join(dir, exe));
  }
  for (const candidate of candidates) {
    try {
      if (fs.statSync(candidate).isFile()) return candidate;
    } catch {
      /* keep looking */
    }
  }
  return null;
}

function workspaceRoot(folder) {
  if (folder && folder.uri) return folder.uri.fsPath;
  const folders = vscode.workspace.workspaceFolders;
  if (folders && folders.length > 0) return folders[0].uri.fsPath;
  return process.cwd();
}

function activate(context) {
  // Fill in sensible defaults so a bare "launch" (or F5 with no launch.json) works.
  const provider = {
    resolveDebugConfiguration(folder, config) {
      const root = workspaceRoot(folder);
      if (!config.type) config.type = 'trace';
      if (!config.request) config.request = 'launch';
      if (!config.name) config.name = 'Trace: Open trace.db';
      if (!config.dbPath) config.dbPath = path.join(root, 'trace.db');
      if (!config.cwd) config.cwd = root;
      return config;
    }
  };
  context.subscriptions.push(
    vscode.debug.registerDebugConfigurationProvider('trace', provider)
  );

  const factory = {
    createDebugAdapterDescriptor(session) {
      const cfg = vscode.workspace.getConfiguration('traceDebugger');
      const root = workspaceRoot(session.workspaceFolder);
      const cwd = (session.configuration && session.configuration.cwd) || root;

      const env = Object.assign({}, process.env);
      if (cfg.get('log')) env.TRACE_DAP_LOG = '1';
      const logFile = cfg.get('logFile');
      if (logFile) {
        env.TRACE_DAP_LOG_FILE = path.isAbsolute(logFile) ? logFile : path.join(root, logFile);
      }
      const options = { cwd, env };

      const adapterPath = findAdapter(root, cfg.get('adapterPath'));
      if (adapterPath) {
        return new vscode.DebugAdapterExecutable(adapterPath, [], options);
      }

      // Only the trace_debugger checkout itself can build the adapter; in any
      // other project `cargo run --bin trace_dap` fails with "no bin target".
      if (fs.existsSync(path.join(root, 'src', 'bin', 'trace_dap.rs'))) {
        return new vscode.DebugAdapterExecutable(
          'cargo',
          ['run', '--quiet', '--bin', 'trace_dap'],
          options
        );
      }

      vscode.window.showErrorMessage(
        'Could not find the trace_dap adapter. Install it with ' +
          '`cargo install --path <trace_debugger> --bin trace_dap`, ' +
          'or set traceDebugger.adapterPath.'
      );
      return null;
    }
  };
  context.subscriptions.push(
    vscode.debug.registerDebugAdapterDescriptorFactory('trace', factory)
  );

  // The Debug Console should show what the program had printed *at the current
  // point*, so stepping backwards has to remove output. DAP can't express that —
  // `output` is append-only and there is no clear — so the adapter asks us to
  // reset, and we replay from here. Clearing first (and awaiting it) keeps the
  // replayed records from being wiped by a late clear.
  context.subscriptions.push(
    vscode.debug.registerDebugAdapterTrackerFactory('trace', {
      createDebugAdapterTracker(session) {
        return {
          onDidSendMessage: async (m) => {
            // Show where the session is in the companion log.
            if (m && m.type === 'event' && m.event === 'stopped') {
              const id = m.body && m.body.traceEventId;
              if (typeof id === 'number') {
                logview.setCurrentEvent({
                  id,
                  dbPath: session.configuration && session.configuration.dbPath,
                });
              }
            }
            if (m && m.type === 'event' && m.event === 'traceConsoleReset') {
              try {
                await vscode.commands.executeCommand(
                  'workbench.debug.panel.action.clearReplAction'
                );
                await session.customRequest('traceReplayOutput', {});
              } catch {
                /* console just keeps its previous text */
              }
            }
          },
        };
      },
    })
  );

  // Editor features for the companion trace.log.
  logview.activate(context);
}

function deactivate() {}

module.exports = { activate, deactivate };
