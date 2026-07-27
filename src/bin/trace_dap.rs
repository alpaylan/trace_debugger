use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::{error::Error, fs::OpenOptions, io, sync::Mutex};

#[derive(Debug, Clone)]
struct EventRow {
    id: i64,
    ts_ns: i64,
    level: String,
    file: Option<String>,
    line: Option<i64>,
    message: String,
    fields_json: String,
    span_id: Option<i64>,
}

fn load_events(conn: &Connection) -> rusqlite::Result<Vec<EventRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
         FROM events ORDER BY ts_ns",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(EventRow {
                id: r.get(0)?,
                ts_ns: r.get(1)?,
                level: r.get(2)?,
                file: r.get(3)?,
                line: r.get(4)?,
                message: r.get(5)?,
                fields_json: r.get(6)?,
                span_id: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[derive(Debug, Clone)]
struct SpanRow {
    id: i64,
    parent_id: Option<i64>,
    name: String,
    file: Option<String>,
    line: Option<i64>,
    fields_json: String,
    ts_start_ns: Option<i64>,
    ts_end_ns: Option<i64>,
}

fn load_spans(conn: &Connection) -> rusqlite::Result<HashMap<i64, SpanRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_id, name, file, line, fields_json, ts_start_ns, ts_end_ns FROM spans",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(SpanRow {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                name: r.get(2)?,
                file: r.get(3)?,
                line: r.get(4)?,
                fields_json: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                ts_start_ns: r.get(6)?,
                ts_end_ns: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().map(|s| (s.id, s)).collect())
}

fn fmt_ts(ns: i64) -> String {
    let s = ns / 1_000_000_000;
    let n = ns % 1_000_000_000;
    let dt = DateTime::<Utc>::from_timestamp(s, n as u32).unwrap_or_else(|| Utc::now());
    dt.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string()
}

/// The working directory used to resolve crate-relative source paths (e.g.
/// `src/main.rs`) to absolute ones the editor can open.
fn cwd_string() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Resolve an event's `file` (usually crate-relative) to an absolute path.
fn abs_path(cwd: &str, file: &str) -> String {
    let p = std::path::Path::new(file);
    if p.is_absolute() || cwd.is_empty() {
        file.to_string()
    } else {
        std::path::Path::new(cwd).join(file).to_string_lossy().into_owned()
    }
}

/// What a stack frame (from the most recent `stackTrace`) points at, so a later
/// `scopes` request can surface the right entity's variables.
#[derive(Debug, Clone, Copy)]
enum FrameRef {
    Event,       // the log event itself (top frame)
    Span(i64),   // an enclosing span row id
}

/// Build a DAP `StackFrame` value. `path` should already be absolute; a missing
/// or empty path yields a null `source` so the editor doesn't try to open it.
fn frame_json(id: i64, name: &str, path: Option<&str>, line: i64) -> Value {
    let source = match path {
        Some(p) if !p.is_empty() => {
            let base = std::path::Path::new(p)
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string());
            json!({"name": base, "path": p})
        }
        _ => Value::Null,
    };
    json!({"id": id, "name": name, "line": line, "column": 1, "source": source})
}

fn scope_json(name: &str, var_ref: i64) -> Value {
    json!({"name": name, "variablesReference": var_ref, "expensive": false})
}

/// Flatten a `fields_json` object into (name, value) pairs for a variables scope.
fn json_fields(fields_json: &str) -> Vec<(String, String)> {
    serde_json::from_str::<Value>(fields_json)
        .ok()
        .and_then(|v| {
            v.as_object()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.to_string())).collect())
        })
        .unwrap_or_default()
}

#[derive(Default)]
struct State {
    events: Vec<EventRow>,
    spans: HashMap<i64, SpanRow>,
    idx: usize,
    cwd: String,                                 // workspace root for path resolution
    breakpoints: HashMap<String, HashSet<i64>>,  // file (as sent by client) -> set(lines)
    var_refs: BTreeMap<i64, Vec<(String, String)>>, // vars reference id -> list of (name,value)
    next_var_ref: i64,
    frames: BTreeMap<i64, FrameRef>,             // frameId -> ref, rebuilt each stackTrace
}

impl State {
    fn new(events: Vec<EventRow>, spans: HashMap<i64, SpanRow>, cwd: String) -> Self {
        Self {
            events,
            spans,
            idx: 0,
            cwd,
            breakpoints: HashMap::new(),
            var_refs: BTreeMap::new(),
            next_var_ref: 1,
            frames: BTreeMap::new(),
        }
    }

    /// Span row ids from the current event's innermost span up to the root.
    fn span_chain(&self) -> Vec<i64> {
        let mut chain = Vec::new();
        let mut cur = self.current().and_then(|ev| ev.span_id);
        let mut guard = 0;
        while let Some(id) = cur {
            match self.spans.get(&id) {
                Some(sp) => {
                    chain.push(id);
                    cur = sp.parent_id;
                }
                None => break,
            }
            guard += 1;
            if guard > 256 {
                break; // defend against a cyclic parent_id
            }
        }
        chain
    }

    fn current(&self) -> Option<&EventRow> {
        self.events.get(self.idx)
    }

    fn at_breakpoint(&self) -> bool {
        if let Some(ev) = self.current() {
            if let (Some(f), Some(l)) = (&ev.file, ev.line) {
                // The editor sends breakpoints with absolute source paths, while
                // events store crate-relative ones. Match on both forms.
                let abs = abs_path(&self.cwd, f);
                let hit = self
                    .breakpoints
                    .get(&abs)
                    .map(|set| set.contains(&l))
                    .unwrap_or(false)
                    || self
                        .breakpoints
                        .get(f)
                        .map(|set| set.contains(&l))
                        .unwrap_or(false);
                return hit;
            }
        }
        false
    }

    fn continue_to_next_breakpoint(&mut self) -> Option<usize> {
        if self.breakpoints.is_empty() {
            return None;
        }
        let saved = self.idx;
        for i in (self.idx + 1)..self.events.len() {
            self.idx = i;
            if self.at_breakpoint() {
                return Some(i);
            }
        }
        self.idx = saved; // no hit: leave the cursor for the caller to place
        None
    }

    /// Park on the last recorded event.
    fn goto_end(&mut self) {
        if !self.events.is_empty() {
            self.idx = self.events.len() - 1;
        }
    }

    fn step_next(&mut self) -> bool {
        if self.idx + 1 < self.events.len() {
            self.idx += 1;
            true
        } else {
            false
        }
    }

    /// Jump straight to an event by its database id. This is the bridge from the
    /// companion `.log` (whose line N is event id N) back into the debugger.
    fn goto_event_id(&mut self, id: i64) -> bool {
        match self.events.iter().position(|e| e.id == id) {
            Some(i) => {
                self.idx = i;
                true
            }
            None => false,
        }
    }

    /// Reverse of `step_next` — the whole run is already recorded, so stepping
    /// backwards is just moving the cursor. Returns false at the very start.
    fn step_back(&mut self) -> bool {
        if self.idx > 0 {
            self.idx -= 1;
            true
        } else {
            false
        }
    }

    /// Reverse of `continue_to_next_breakpoint`: scan backwards for the previous
    /// event at a breakpoint. Only moves the cursor if one is found.
    fn reverse_continue_to_breakpoint(&mut self) -> Option<usize> {
        if self.breakpoints.is_empty() || self.idx == 0 {
            return None;
        }
        let saved = self.idx;
        for i in (0..self.idx).rev() {
            self.idx = i;
            if self.at_breakpoint() {
                return Some(i);
            }
        }
        self.idx = saved;
        None
    }

    fn step_in(&mut self) -> bool {
        if let Some(cur) = self.current() {
            let cur_ts = cur.ts_ns;
            if let Some(sid) = cur.span_id {
                for i in (self.idx + 1)..self.events.len() {
                    let r = &self.events[i];
                    if r.span_id == Some(sid) && r.ts_ns > cur_ts {
                        self.idx = i;
                        return true;
                    }
                }
            }
        }
        false
    }

    fn step_out(&mut self) -> bool {
        if let Some(cur) = self.current() {
            let cur_sid = cur.span_id;
            for i in (self.idx + 1)..self.events.len() {
                let r = &self.events[i];
                if r.span_id != cur_sid {
                    self.idx = i;
                    return true;
                }
            }
        }
        false
    }

    fn alloc_vars(&mut self, vars: Vec<(String, String)>) -> i64 {
        let id = self.next_var_ref;
        self.next_var_ref += 1;
        self.var_refs.insert(id, vars);
        id
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    seq: i64,
    #[serde(rename = "type")]
    _type: String,
    command: String,
    #[serde(default)]
    arguments: Value,
}

/// All outgoing DAP messages are built here, in ONE place, so field names and
/// casing cannot drift per call site. (A stray `rename_all = "camelCase"` once
/// turned `request_seq` into `requestSeq`, which the client can't match to its
/// request, so `launch` was never sent and every VS Code session hung.) Each
/// message also gets a unique, monotonically increasing `seq`. The
/// `tests/dap_protocol.rs` integration test validates everything this emits
/// against the official DAP JSON schema.
mod proto {
    use serde_json::{Value, json};
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicI64, Ordering};

    static SEQ: AtomicI64 = AtomicI64::new(1);

    fn next_seq() -> i64 {
        SEQ.fetch_add(1, Ordering::Relaxed)
    }

    /// A DAP `response` envelope. Note the snake_case `request_seq`, per spec.
    pub fn response(
        request_seq: i64,
        command: &str,
        success: bool,
        message: Option<&str>,
        body: Option<Value>,
    ) -> Value {
        let mut m = json!({
            "seq": next_seq(),
            "type": "response",
            "request_seq": request_seq,
            "success": success,
            "command": command,
        });
        if let Some(msg) = message {
            m["message"] = json!(msg);
        }
        if let Some(b) = body {
            m["body"] = b;
        }
        m
    }

    /// A DAP `event` envelope.
    pub fn event(name: &str, body: Value) -> Value {
        json!({ "seq": next_seq(), "type": "event", "event": name, "body": body })
    }

    /// Frame and write one protocol message to the DAP stream (stdout).
    pub fn write<W: Write>(out: &mut W, msg: &Value) -> io::Result<()> {
        let s = msg.to_string();
        write!(out, "Content-Length: {}\r\n\r\n{}", s.len(), s)?;
        out.flush()
    }
}

fn send_response<W: Write>(
    out: &mut W,
    request_seq: i64,
    command: &str,
    success: bool,
    message: Option<&str>,
    body: Option<Value>,
) -> io::Result<()> {
    proto::write(out, &proto::response(request_seq, command, success, message, body))
}

fn send_event<W: Write>(out: &mut W, event: &str, body: Value) -> io::Result<()> {
    proto::write(out, &proto::event(event, body))
}

/// Most output replayed at once when rebuilding the console after a rewind.
const CONSOLE_REPLAY_CAP: usize = 500;

/// Tell the user something about the session itself (as opposed to replaying the
/// program's output). Used at the ends of the recording: without a word there,
/// pressing Step just does nothing visible, which reads as the session being
/// stuck rather than finished.
fn send_notice<W: Write>(out: &mut W, text: &str) -> io::Result<()> {
    send_event(
        out,
        "output",
        json!({ "category": "important", "output": format!("{text}\n") }),
    )
}

/// What to say when a step runs off either end of the recording.
fn boundary_notice(state: &Option<State>, at_end: bool) -> String {
    let total = state.as_ref().map(|s| s.events.len()).unwrap_or(0);
    if at_end {
        format!("— end of trace ({total} records). Step back to review, or stop the session. —")
    } else {
        "— start of trace. Step forward, or stop the session. —".to_string()
    }
}

/// One record's text as a DAP `output` event. `source`/`line` make the console
/// line clickable back to the code.
///
/// (Adapter *diagnostics* never come here — those go to stderr; writing them to
/// the protocol stream is what once desynced the client.)
fn emit_record<W: Write>(out: &mut W, s: &State, ev: &EventRow) -> io::Result<()> {
    let category = match ev.level.as_str() {
        "PRINT" => "stdout",
        "ERROR" | "WARN" => "stderr",
        _ => "console",
    };
    let mut text = ev.message.clone();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let mut body = json!({ "category": category, "output": text });
    if let Some(f) = ev.file.as_deref().filter(|f| !f.is_empty()) {
        let path = abs_path(&s.cwd, f);
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|x| x.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        body["source"] = json!({ "name": name, "path": path });
        if let Some(l) = ev.line {
            body["line"] = json!(l);
        }
    }
    send_event(out, "output", body)
}

fn emit_range<W: Write>(out: &mut W, s: &State, from: usize, to: usize) -> io::Result<()> {
    for i in from..=to.min(s.events.len().saturating_sub(1)) {
        if let Some(ev) = s.events.get(i) {
            emit_record(out, s, ev)?;
        }
    }
    Ok(())
}

/// Keep the console showing what the program had printed *at the current point*,
/// rather than a history of where the user has been.
///
/// Moving forward is easy: emit the records just passed over, exactly as a live
/// program would have printed them (so continuing over fifty records prints all
/// fifty, not just the one landed on). Moving backward has to *remove* output,
/// which DAP cannot express — `output` is append-only and there is no clear. So
/// the adapter asks the client to reset the console (`traceConsoleReset`) and
/// replays the run up to the new position when the client asks for it. A client
/// that ignores the event simply keeps the stale text; nothing duplicates.
fn sync_console<W: Write>(
    out: &mut W,
    state: &Option<State>,
    emitted: &mut Option<usize>,
) -> io::Result<()> {
    let Some(s) = state.as_ref() else {
        return Ok(());
    };
    if s.events.is_empty() {
        return Ok(());
    }
    let cur = s.idx;
    match *emitted {
        None => {
            emit_range(out, s, 0, cur)?;
            *emitted = Some(cur);
        }
        Some(prev) if cur > prev => {
            emit_range(out, s, prev + 1, cur)?;
            *emitted = Some(cur);
        }
        Some(prev) if cur < prev => {
            *emitted = Some(cur);
            send_event(out, "traceConsoleReset", json!({ "eventIndex": cur }))?;
        }
        _ => {}
    }
    Ok(())
}

/// The id of the record the session is sitting on, carried on every stop so the
/// client can show the position in the companion log without a round trip.
/// (DAP allows extra properties on an event body; clients that don't know the
/// field ignore it.)
fn stopped_body(state: &Option<State>, reason: &str) -> Value {
    let mut body = json!({"reason": reason, "threadId": 1, "preserveFocusHint": false});
    if let Some(id) = state.as_ref().and_then(|s| s.current()).map(|ev| ev.id) {
        body["traceEventId"] = json!(id);
    }
    body
}

fn send_stopped<W: Write>(out: &mut W, state: &Option<State>, reason: &str) -> io::Result<()> {
    send_event(out, "stopped", stopped_body(state, reason))
}

/// A stop carrying a human-readable reason, shown in the UI as-is.
fn send_stopped_desc<W: Write>(
    out: &mut W,
    state: &Option<State>,
    reason: &str,
    description: &str,
) -> io::Result<()> {
    let mut body = stopped_body(state, reason);
    body["description"] = json!(description);
    send_event(out, "stopped", body)
}

static mut LOG_FILE: Option<Mutex<io::BufWriter<std::fs::File>>> = None;

fn log_stderr(msg: &str) {
    let ts = chrono::Utc::now().to_rfc3339();
    eprintln!("[trace_dap {ts}] {msg}");
    unsafe {
        #[allow(static_mut_refs)]
        if let Some(f) = LOG_FILE.as_mut() {
            let mut w = f.lock().unwrap();
            let _ = writeln!(w, "[trace_dap {ts}] {msg}");
            let _ = w.flush();
        }
    }
}

fn log_output<W: Write>(_out: &mut W, _enabled: bool, msg: &str) {
    // Adapter diagnostics go to stderr and the optional log file ONLY. They must
    // never be written to stdout as DAP `output` events: stdout is the protocol
    // channel, and emitting an event there — especially before the `initialize`
    // response — desyncs strict clients like VS Code (it then never sends
    // `launch`, and the session hangs). Program output would be a real `output`
    // event; internal logging is not program output.
    log_stderr(msg);
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut state: Option<State> = None;
    let mut stopped_once: bool = false;
    // Highest record index whose text the console already shows.
    let mut emitted_upto: Option<usize> = None;
    let log_enabled = std::env::var("TRACE_DAP_LOG").is_ok();
    if let Ok(path) = std::env::var("TRACE_DAP_LOG_FILE") {
        if !path.is_empty() {
            if let Ok(file) = OpenOptions::new().create(true).append(true).open(path) {
                unsafe {
                    LOG_FILE = Some(Mutex::new(io::BufWriter::new(file)));
                }
            }
        }
    }
    log_output(&mut stdout, log_enabled, "adapter start");

    loop {
        // Read Content-Length header
        let mut buf = [0u8; 1];
        // Read until \r\n\r\n
        let mut header_bytes: Vec<u8> = Vec::new();
        while stdin.read(&mut buf)? == 1 {
            header_bytes.push(buf[0]);
            let len = header_bytes.len();
            if len >= 4 && &header_bytes[len - 4..] == b"\r\n\r\n" {
                break;
            }
        }
        if header_bytes.is_empty() {
            log_output(&mut stdout, log_enabled, "stdin eof");
            break;
        }
        let header = String::from_utf8_lossy(&header_bytes).to_string();
        let mut content_length: usize = 0;
        for line in header.split("\r\n") {
            if let Some(rest) = line.strip_prefix("Content-Length: ") {
                content_length = rest.trim().parse::<usize>().unwrap_or(0);
            }
        }
        if content_length == 0 {
            log_output(&mut stdout, log_enabled, "no content-length, skipping");
            continue;
        }
        let mut body = vec![0u8; content_length];
        stdin.read_exact(&mut body)?;
        let req: Request = match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => {
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("json parse error: {e:?}"),
                );
                continue;
            }
        };
        log_output(
            &mut stdout,
            log_enabled,
            &format!("recv command={} seq={}", req.command, req.seq),
        );

        match req.command.as_str() {
            "initialize" => {
                let capabilities = json!({
                    "supportsConfigurationDoneRequest": true,
                    "supportsStepInTargetsRequest": false,
                    "supportsSetVariable": false,
                    "supportsTerminateRequest": true,
                    "supportsInspectVariablesRequest": true,
                    "supportTerminateDebuggee": false,
                    // The run is already recorded, so we can move the cursor in
                    // either direction. This lights up VS Code's Step Back and
                    // Reverse Continue buttons (DAP `stepBack`/`reverseContinue`).
                    "supportsStepBack": true,
                });
                send_response(&mut stdout, req.seq, "initialize", true, None, Some(capabilities))?;
                log_output(&mut stdout, log_enabled, "initialize: capabilities sent");
                // Per DAP, server should emit 'initialized' now so client can configure
                send_event(&mut stdout, "initialized", json!({}))?;
            }
            "launch" => {
                let db_path = req
                    .arguments
                    .get("dbPath")
                    .and_then(|v| v.as_str())
                    .unwrap_or("trace.db")
                    .to_string();
                // Prefer an explicit cwd from the client so crate-relative source
                // paths resolve; fall back to the adapter's own working directory.
                let cwd = req
                    .arguments
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(cwd_string);

                let loaded = Connection::open(&db_path).and_then(|conn| {
                    let events = load_events(&conn)?;
                    let spans = load_spans(&conn)?;
                    Ok((events, spans))
                });
                match loaded {
                    Ok((events, spans)) => {
                        let count = events.len();
                        state = Some(State::new(events, spans, cwd));
                        send_response(&mut stdout, req.seq, "launch", true, None, None)?;
                        log_output(
                            &mut stdout,
                            log_enabled,
                            &format!("launched dbPath={} events={}", db_path, count),
                        );
                        if let Ok(conn) = Connection::open(&db_path) {
                            let ver = trace_debugger::read_meta(&conn, "schema_version")
                                .and_then(|v| v.parse::<i64>().ok());
                            match ver {
                                Some(v) if v == trace_debugger::SCHEMA_VERSION => {}
                                Some(v) => log_output(
                                    &mut stdout,
                                    log_enabled,
                                    &format!(
                                        "warning: schema v{v} != supported v{}",
                                        trace_debugger::SCHEMA_VERSION
                                    ),
                                ),
                                None => log_output(
                                    &mut stdout,
                                    log_enabled,
                                    "warning: no schema metadata (legacy trace); reading best-effort",
                                ),
                            }
                        }
                    }
                    Err(e) => {
                        send_response(&mut stdout, req.seq, "launch", false, Some("failed to open trace database"), None)?;
                        log_output(
                            &mut stdout,
                            log_enabled,
                            &format!("launch failed dbPath={} err={e:?}", db_path),
                        );
                    }
                }
                // Note: `initialized` was already emitted after `initialize`; do not
                // send it again here (that made some clients re-run configuration).
            }
            "configurationDone" => {
                // If launch didn't arrive (some clients send it later), try to initialize from env
                if state.is_none() {
                    if let Ok(db_path) = std::env::var("TRACE_DB_PATH") {
                        // Never `?` here: a bad or legacy database would exit the
                        // adapter mid-session without answering this request, and
                        // the client would hang waiting for the response.
                        match Connection::open(&db_path).and_then(|conn| {
                            let events = load_events(&conn)?;
                            Ok((events, load_spans(&conn)?))
                        }) {
                            Ok((events, spans)) => {
                                state = Some(State::new(events, spans, cwd_string()));
                                log_output(
                                    &mut stdout,
                                    log_enabled,
                                    &format!(
                                        "configurationDone: loaded from TRACE_DB_PATH={}",
                                        db_path
                                    ),
                                );
                            }
                            Err(e) => log_output(
                                &mut stdout,
                                log_enabled,
                                &format!("configurationDone: load failed for {db_path}: {e:?}"),
                            ),
                        }
                    } else {
                        log_output(&mut stdout, log_enabled, "configurationDone: TRACE_DB_PATH not set");
                    }
                }
                // Now pause immediately so UI can display frames/variables
                if !stopped_once {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "entry")?;
                    stopped_once = true;
                }
                send_response(&mut stdout, req.seq, "configurationDone", true, None, None)?;
            }
            "threads" => {
                log_output(&mut stdout, log_enabled, "threads");
                send_response(&mut stdout, req.seq, "threads", true, None, Some(json!({"threads": [{"id":1, "name":"trace"}]})))?;
            }
            "stackTrace" => {
                log_output(&mut stdout, log_enabled, "stackTrace");
                // The client always issues stackTrace first after a stop, so this is
                // where we (re)build the frame map and reset the per-stop var refs.
                let frames: Vec<Value> = if let Some(s) = state.as_mut() {
                    s.frames.clear();
                    s.var_refs.clear();
                    s.next_var_ref = 1;
                    match s.current().cloned() {
                        Some(ev) => {
                            let chain = s.span_chain();
                            let mut out = Vec::with_capacity(chain.len() + 1);
                            // Top frame: the log event, at its own file:line.
                            let ev_path = ev
                                .file
                                .as_deref()
                                .filter(|f| !f.is_empty())
                                .map(|f| abs_path(&s.cwd, f));
                            s.frames.insert(1000, FrameRef::Event);
                            out.push(frame_json(
                                1000,
                                &format!("[{}] {}", ev.level, ev.message),
                                ev_path.as_deref(),
                                ev.line.unwrap_or(1),
                            ));
                            // Enclosing spans, innermost -> root.
                            for (i, span_id) in chain.iter().enumerate() {
                                let sp = s.spans[span_id].clone();
                                let fid = 1001 + i as i64;
                                let sp_path = sp
                                    .file
                                    .as_deref()
                                    .filter(|f| !f.is_empty())
                                    .map(|f| abs_path(&s.cwd, f));
                                s.frames.insert(fid, FrameRef::Span(*span_id));
                                out.push(frame_json(
                                    fid,
                                    &sp.name,
                                    sp_path.as_deref(),
                                    sp.line.unwrap_or(1),
                                ));
                            }
                            out
                        }
                        None => {
                            s.frames.insert(1000, FrameRef::Event);
                            vec![frame_json(1000, "end", None, 1)]
                        }
                    }
                } else {
                    vec![frame_json(1000, "end", None, 1)]
                };
                let total = frames.len();
                send_response(&mut stdout, req.seq, "stackTrace", true, None, Some(json!({"stackFrames": frames, "totalFrames": total})))?;
            }
            "scopes" => {
                log_output(&mut stdout, log_enabled, "scopes");
                let frame_id = req
                    .arguments
                    .get("frameId")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(1000);
                let mut scopes = vec![];
                if let Some(s) = state.as_mut() {
                    let fref = s.frames.get(&frame_id).copied().unwrap_or(FrameRef::Event);
                    match fref {
                        FrameRef::Event => {
                            if let Some(ev) = s.current().cloned() {
                                let meta: Vec<(String, String)> = vec![
                                    ("id", ev.id.to_string()),
                                    ("level", ev.level.clone()),
                                    ("message", ev.message.clone()),
                                    ("timestamp", fmt_ts(ev.ts_ns)),
                                    (
                                        "span_id",
                                        ev.span_id.map(|v| v.to_string()).unwrap_or_default(),
                                    ),
                                ]
                                .into_iter()
                                .map(|(k, v)| (k.to_string(), v))
                                .collect();
                                let ev_ref = s.alloc_vars(meta);
                                let fields_ref = s.alloc_vars(json_fields(&ev.fields_json));
                                scopes.push(scope_json("Event", ev_ref));
                                scopes.push(scope_json("Event Fields", fields_ref));
                            }
                        }
                        FrameRef::Span(id) => {
                            if let Some(sp) = s.spans.get(&id).cloned() {
                                let dur = match (sp.ts_start_ns, sp.ts_end_ns) {
                                    (Some(a), Some(b)) => {
                                        format!("{:.3} ms", (b - a) as f64 / 1e6)
                                    }
                                    _ => "n/a".to_string(),
                                };
                                let meta: Vec<(String, String)> = vec![
                                    ("id", sp.id.to_string()),
                                    ("name", sp.name.clone()),
                                    (
                                        "parent_id",
                                        sp.parent_id.map(|v| v.to_string()).unwrap_or_default(),
                                    ),
                                    ("duration", dur),
                                ]
                                .into_iter()
                                .map(|(k, v)| (k.to_string(), v))
                                .collect();
                                let sp_ref = s.alloc_vars(meta);
                                let fields_ref = s.alloc_vars(json_fields(&sp.fields_json));
                                scopes.push(scope_json("Span", sp_ref));
                                scopes.push(scope_json("Span Fields", fields_ref));
                            }
                        }
                    }
                }
                send_response(&mut stdout, req.seq, "scopes", true, None, Some(json!({"scopes": scopes})))?;
            }
            "variables" => {
                log_output(&mut stdout, log_enabled, "variables");
                let vars_ref = req
                    .arguments
                    .get("variablesReference")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let vars = state
                    .as_ref()
                    .and_then(|s| s.var_refs.get(&vars_ref))
                    .cloned()
                    .unwrap_or_default();
                // A variable's value renders on one line in the UI, so a
                // multi-line value (a rendered board, a pretty-printed struct)
                // would be unreadable. Give those children — one per line — so
                // the value can be expanded and read in place.
                let mut variables: Vec<Value> = Vec::with_capacity(vars.len());
                for (name, value) in vars {
                    let lines: Vec<&str> = value.lines().collect();
                    let child_ref = if lines.len() > 1 {
                        state
                            .as_mut()
                            .map(|s| {
                                let children = lines
                                    .iter()
                                    .enumerate()
                                    .map(|(i, l)| (format!("[{i}]"), l.to_string()))
                                    .collect::<Vec<_>>();
                                s.alloc_vars(children)
                            })
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    let summary = if lines.len() > 1 {
                        format!("{} ⏎ ({} lines)", lines.first().copied().unwrap_or(""), lines.len())
                    } else {
                        value
                    };
                    variables.push(json!({
                        "name": name,
                        "value": summary,
                        "variablesReference": child_ref,
                    }));
                }
                send_response(&mut stdout, req.seq, "variables", true, None, Some(json!({"variables": variables})))?;
            }
             "setExceptionBreakpoints" => {
                 log_output(&mut stdout, log_enabled, "setExceptionBreakpoints");
                 send_response(&mut stdout, req.seq, "setExceptionBreakpoints", true, None, None)?;
                 // Fallback: some clients may delay 'launch' — try to initialize from env here if not yet initialized
                 if state.is_none() {
                     if let Ok(db_path) = std::env::var("TRACE_DB_PATH") {
                         match Connection::open(&db_path) {
                             Ok(conn) => {
                                 match load_events(&conn).and_then(|events| {
                                     Ok((events, load_spans(&conn)?))
                                 }) {
                                     Ok((events, spans)) => {
                                         state = Some(State::new(events, spans, cwd_string()));
                                         log_output(
                                             &mut stdout,
                                             log_enabled,
                                             &format!("setExceptionBreakpoints: loaded from TRACE_DB_PATH={}", db_path),
                                         );
                                         // Immediately report stopped so client can query stack/vars,
                                         // even if configurationDone hasn't been seen yet.
                                         if !stopped_once {
                                             sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "entry")?;
                                             stopped_once = true;
                                         }
                                     }
                                     Err(e) => {
                                         log_output(
                                             &mut stdout,
                                             log_enabled,
                                             &format!("setExceptionBreakpoints: load_events error: {e:?}"),
                                         );
                                     }
                                 }
                             }
                             Err(e) => {
                                 log_output(
                                     &mut stdout,
                                     log_enabled,
                                     &format!("setExceptionBreakpoints: open db error: {e:?} path={}", db_path),
                                 );
                             }
                         }
                     } else {
                         log_output(&mut stdout, log_enabled, "setExceptionBreakpoints: TRACE_DB_PATH not set");
                     }
                 }
             }
            "setBreakpoints" => {
                let file = req
                    .arguments
                    .get("source")
                    .and_then(|s| s.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let bps = req
                    .arguments
                    .get("breakpoints")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut lines: HashSet<i64> = HashSet::new();
                for bp in &bps {
                    if let Some(l) = bp.get("line").and_then(|v| v.as_i64()) {
                        lines.insert(l);
                    }
                }
                if let Some(st) = state.as_mut() {
                    st.breakpoints.insert(file.clone(), lines);
                }
                let count = state
                    .as_ref()
                    .map(|s| s.breakpoints.get(&file).map(|s| s.len()).unwrap_or(0))
                    .unwrap_or(0);
                let reply_bps: Vec<Value> = bps
                    .into_iter()
                    .map(|bp| {
                        let l = bp.get("line").and_then(|v| v.as_i64()).unwrap_or(1);
                        json!({"verified": true, "line": l})
                    })
                    .collect();
                send_response(&mut stdout, req.seq, "setBreakpoints", true, None, Some(json!({"breakpoints": reply_bps})))?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("setBreakpoints file={} count={}", file, count),
                );
            }
            "continue" => {
                let stop = state
                    .as_mut()
                    .and_then(|st| st.continue_to_next_breakpoint());
                send_response(&mut stdout, req.seq, "continue", true, None, Some(json!({"allThreadsContinued": true})))?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("continue stop_at={:?}", stop),
                );
                // Reaching the end is not the end of the session: this is a
                // recording, and you can step back out of it. Park on the last
                // event and stay live — the user ends the session with Stop.
                if stop.is_some() {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "breakpoint")?;
                } else {
                    if let Some(s) = state.as_mut() {
                        s.goto_end();
                    }
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_notice(&mut stdout, &boundary_notice(&state, true))?;
                    send_stopped_desc(&mut stdout, &state, "pause", "End of trace")?;
                }
            }
            "next" => {
                let ok = state.as_mut().map(|s| s.step_next()).unwrap_or(false);
                send_response(&mut stdout, req.seq, "next", true, None, None)?;
                log_output(&mut stdout, log_enabled, &format!("next ok={}", ok));
                if ok {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "step")?;
                } else {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_notice(&mut stdout, &boundary_notice(&state, true))?;
                    send_stopped_desc(&mut stdout, &state, "pause", "End of trace")?;
                }
            }
            // Reverse execution. The run is recorded, so these just walk the
            // cursor backwards. Hitting the start is NOT the end of the session
            // (unlike running off the end), so we stay put and report a stop
            // rather than terminating — the user can still step forward again.
            "stepBack" => {
                let ok = state.as_mut().map(|s| s.step_back()).unwrap_or(false);
                send_response(&mut stdout, req.seq, "stepBack", true, None, None)?;
                log_output(&mut stdout, log_enabled, &format!("stepBack ok={}", ok));
                sync_console(&mut stdout, &state, &mut emitted_upto)?;
                if !ok {
                    send_notice(&mut stdout, &boundary_notice(&state, false))?;
                }
                send_stopped(&mut stdout, &state, "step")?;
            }
            "reverseContinue" => {
                let stop = state
                    .as_mut()
                    .and_then(|s| s.reverse_continue_to_breakpoint());
                send_response(
                    &mut stdout,
                    req.seq,
                    "reverseContinue",
                    true,
                    None,
                    Some(json!({"allThreadsContinued": true})),
                )?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("reverseContinue stop_at={:?}", stop),
                );
                sync_console(&mut stdout, &state, &mut emitted_upto)?;
                if stop.is_none() {
                    send_notice(&mut stdout, "— no earlier breakpoint. —")?;
                }
                send_stopped(
                    &mut stdout,
                    &state,
                    if stop.is_some() { "breakpoint" } else { "step" },
                )?;
            }
            "stepIn" => {
                let ok = state.as_mut().map(|s| s.step_in()).unwrap_or(false);
                send_response(&mut stdout, req.seq, "stepIn", true, None, None)?;
                log_output(&mut stdout, log_enabled, &format!("stepIn ok={}", ok));
                if ok {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "step")?;
                } else {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_notice(&mut stdout, &boundary_notice(&state, true))?;
                    send_stopped_desc(&mut stdout, &state, "pause", "End of trace")?;
                }
            }
            "stepOut" => {
                let ok = state.as_mut().map(|s| s.step_out()).unwrap_or(false);
                send_response(&mut stdout, req.seq, "stepOut", true, None, None)?;
                log_output(&mut stdout, log_enabled, &format!("stepOut ok={}", ok));
                if ok {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "step")?;
                } else {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_notice(&mut stdout, &boundary_notice(&state, true))?;
                    send_stopped_desc(&mut stdout, &state, "pause", "End of trace")?;
                }
            }
            // Rebuild the console after a rewind: the client clears it, then asks
            // for the run up to the current position (capped, newest last).
            "traceReplayOutput" => {
                if let Some(s) = state.as_ref() {
                    let cur = s.idx;
                    let start = cur.saturating_sub(CONSOLE_REPLAY_CAP);
                    if start > 0 {
                        send_event(
                            &mut stdout,
                            "output",
                            json!({
                                "category": "console",
                                "output": format!("… {start} earlier records omitted\n"),
                            }),
                        )?;
                    }
                    emit_range(&mut stdout, s, start, cur)?;
                    emitted_upto = Some(cur);
                }
                send_response(&mut stdout, req.seq, "traceReplayOutput", true, None, None)?;
            }
            // Custom request (not part of DAP): jump to an event by id, so the
            // companion .log can drive the debugger — clicking a log line moves
            // the stack/variables/editor to that moment.
            "traceGoto" => {
                let event_id = req.arguments.get("eventId").and_then(|v| v.as_i64());
                let ok = match (state.as_mut(), event_id) {
                    (Some(s), Some(id)) => s.goto_event_id(id),
                    _ => false,
                };
                send_response(
                    &mut stdout,
                    req.seq,
                    "traceGoto",
                    ok,
                    if ok { None } else { Some("no such event") },
                    None,
                )?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("traceGoto event_id={event_id:?} ok={ok}"),
                );
                if ok {
                    sync_console(&mut stdout, &state, &mut emitted_upto)?;
                    send_stopped(&mut stdout, &state, "goto")?;
                }
            }
            "disconnect" | "terminate" => {
                send_response(&mut stdout, req.seq, &req.command, true, None, None)?;
                log_output(&mut stdout, log_enabled, "disconnect/terminate");
                break;
            }
            _ => {
                send_response(&mut stdout, req.seq, &req.command, false, Some("unsupported"), None)?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("unsupported command={}", req.command),
                );
            }
        }
    }

    Ok(())
}
