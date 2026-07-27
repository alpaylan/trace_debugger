// Minimal VS Code extension: registers the `trace` debug type and points it at
// the `trace_dap` adapter binary. Plain JS on purpose — no build/compile step.
const vscode = require('vscode');
const path = require('path');
const fs = require('fs');
const logview = require('./logview');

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

      // 1) Explicit adapter path from settings.
      let adapterPath = cfg.get('adapterPath');
      // 2) Built debug binary in the workspace.
      if (!adapterPath) {
        const exe = process.platform === 'win32' ? 'trace_dap.exe' : 'trace_dap';
        const built = path.join(root, 'target', 'debug', exe);
        if (fs.existsSync(built)) adapterPath = built;
      }
      if (adapterPath && fs.existsSync(adapterPath)) {
        return new vscode.DebugAdapterExecutable(adapterPath, [], options);
      }

      // 3) Fall back to `cargo run` (slower on first launch while it builds).
      return new vscode.DebugAdapterExecutable(
        'cargo',
        ['run', '--quiet', '--bin', 'trace_dap'],
        options
      );
    }
  };
  context.subscriptions.push(
    vscode.debug.registerDebugAdapterDescriptorFactory('trace', factory)
  );

  // Editor features for the companion trace.log.
  logview.activate(context);
}

function deactivate() {}

module.exports = { activate, deactivate };
