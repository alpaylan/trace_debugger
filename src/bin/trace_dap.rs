use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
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

fn fmt_ts(ns: i64) -> String {
    let s = ns / 1_000_000_000;
    let n = ns % 1_000_000_000;
    let dt = DateTime::<Utc>::from_timestamp(s, n as u32).unwrap_or_else(|| Utc::now());
    dt.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string()
}

#[derive(Default)]
struct State {
    events: Vec<EventRow>,
    idx: usize,
    breakpoints: HashMap<String, HashSet<i64>>, // file -> set(lines)
    var_refs: BTreeMap<i64, Vec<(String, String)>>, // vars reference id -> list of (name,value)
    next_var_ref: i64,
}

impl State {
    fn new(events: Vec<EventRow>) -> Self {
        Self {
            events,
            idx: 0,
            breakpoints: HashMap::new(),
            var_refs: BTreeMap::new(),
            next_var_ref: 1,
        }
    }

    fn current(&self) -> Option<&EventRow> {
        self.events.get(self.idx)
    }

    fn at_breakpoint(&self) -> bool {
        if let Some(ev) = self.current() {
            if let (Some(f), Some(l)) = (&ev.file, ev.line) {
                return self
                    .breakpoints
                    .get(f)
                    .map(|set| set.contains(&l))
                    .unwrap_or(false);
            }
        }
        false
    }

    fn continue_to_next_breakpoint(&mut self) -> Option<usize> {
        if self.breakpoints.is_empty() {
            return None;
        }
        let start = self.idx + 1;
        for i in start..self.events.len() {
            self.idx = i;
            if self.at_breakpoint() {
                return Some(i);
            }
        }
        None
    }

    fn step_next(&mut self) -> bool {
        if self.idx + 1 < self.events.len() {
            self.idx += 1;
            true
        } else {
            false
        }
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
    r#type: String,
    command: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Response<'a> {
    seq: i64,
    #[serde(rename = "type")]
    r#type: &'a str,
    request_seq: i64,
    success: bool,
    command: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<Value>,
}

fn write_msg<W: Write>(out: &mut W, v: &Value) -> io::Result<()> {
    let s = v.to_string();
    write!(out, "Content-Length: {}\r\n\r\n{}", s.len(), s)?;
    out.flush()
}

fn send_event<W: Write>(out: &mut W, event: &str, body: Value) -> io::Result<()> {
    let v = json!({
        "type": "event",
        "seq": 0,
        "event": event,
        "body": body
    });
    write_msg(out, &v)
}

fn send_stopped<W: Write>(out: &mut W, reason: &str) -> io::Result<()> {
    send_event(
        out,
        "stopped",
        json!({"reason": reason, "threadId": 1, "preserveFocusHint": false}),
    )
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

fn log_output<W: Write>(out: &mut W, enabled: bool, msg: &str) {
    log_stderr(msg);
    if enabled {
        let _ = send_event(
            out,
            "output",
            json!({"category":"console","output": format!("[trace_dap] {msg}\n")}),
        );
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut state: Option<State> = None;
    let mut config_done: bool = false;
    let mut stopped_once: bool = false;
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
        let mut header = String::new();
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
        header = String::from_utf8_lossy(&header_bytes).to_string();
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
                });
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "initialize",
                    message: None,
					body: Some(capabilities),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(&mut stdout, log_enabled, "initialize: capabilities sent");
                // Per DAP, server should emit 'initialized' now so client can configure
                send_event(&mut stdout, "initialized", json!({}))?;
            }
            "launch" => {
                let db_path = req
                    .arguments
                    .get("dbPath")
                    .and_then(|v| v.as_str())
                    .unwrap_or("trace.db");
                let conn = Connection::open(db_path)?;
                let events = load_events(&conn)?;
                state = Some(State::new(events));
                let count = state.as_ref().map(|s| s.events.len()).unwrap_or(0);
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "launch",
                    message: None,
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("launched dbPath={} events={}", db_path, count),
                );
                // Signal client to configure breakpoints now
                send_event(&mut stdout, "initialized", json!({}))?;
            }
            "configurationDone" => {
                config_done = true;
                // If launch didn't arrive (some clients send it later), try to initialize from env
                if state.is_none() {
                    if let Ok(db_path) = std::env::var("TRACE_DB_PATH") {
                        let conn = Connection::open(&db_path)?;
                        let events = load_events(&conn)?;
                        state = Some(State::new(events));
                        log_output(
                            &mut stdout,
                            log_enabled,
                            &format!("configurationDone: loaded from TRACE_DB_PATH={}", db_path),
                        );
                    } else {
                        log_output(&mut stdout, log_enabled, "configurationDone: TRACE_DB_PATH not set");
                    }
                }
                // Now pause immediately so UI can display frames/variables
                if !stopped_once {
                    send_stopped(&mut stdout, "entry")?;
                    stopped_once = true;
                }
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "configurationDone",
                    message: None,
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
            }
            "threads" => {
                log_output(&mut stdout, log_enabled, "threads");
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "threads",
                    message: None,
                    body: Some(json!({"threads": [{"id":1, "name":"trace"}]})),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
            }
            "stackTrace" => {
                log_output(&mut stdout, log_enabled, "stackTrace");
                let st = state.as_ref().and_then(|s| s.current());
                let (name, file, line) = if let Some(ev) = st {
                    (
                        format!("[{}] {}", ev.level, ev.message),
                        ev.file.clone().unwrap_or_default(),
                        ev.line.unwrap_or(1),
                    )
                } else {
                    ("end".to_string(), String::new(), 1)
                };
                let frames = json!([{
                    "id": 1000, "name": name,
                    "line": line, "column": 1,
                    "source": {"name": file, "path": file},
                }]);
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "stackTrace",
                    message: None,
                    body: Some(json!({"stackFrames": frames, "totalFrames": 1})),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
            }
            "scopes" => {
                log_output(&mut stdout, log_enabled, "scopes");
                let mut scopes = vec![];
                if let Some(st) = state.as_mut().and_then(|s| s.current().cloned()) {
                    let mut ev_vars = vec![
                        ("id".to_string(), st.id.to_string()),
                        ("level".to_string(), st.level),
                        ("timestamp".to_string(), fmt_ts(st.ts_ns)),
                        (
                            "span_id".to_string(),
                            st.span_id.map(|v| v.to_string()).unwrap_or_default(),
                        ),
                    ];
                    let ev_ref = state
                        .as_mut()
                        .unwrap()
                        .alloc_vars(ev_vars.drain(..).map(|(k, v)| (k, v)).collect());
                    let fields_ref = state.as_mut().unwrap().alloc_vars(
                        serde_json::from_str::<Value>(&st.fields_json)
                            .unwrap_or(Value::Null)
                            .as_object()
                            .map(|m| {
                                m.iter()
                                    .map(|(k, v)| (k.clone(), v.to_string()))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default(),
                    );
                    scopes.push(
                        json!({"name":"Event","variablesReference": ev_ref, "expensive": false}),
                    );
                    scopes.push(json!({"name":"Fields","variablesReference": fields_ref, "expensive": false}));
                }
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "scopes",
                    message: None,
                    body: Some(json!({"scopes": scopes})),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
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
                let variables: Vec<Value> = vars
					.into_iter()
					.map(|(name, value)| {
						json!({"name": name, "value": value, "variablesReference": 0})
					})
					.collect();
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "variables",
                    message: None,
                    body: Some(json!({"variables": variables})),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
            }
             "setExceptionBreakpoints" => {
                 log_output(&mut stdout, log_enabled, "setExceptionBreakpoints");
                 let resp = Response {
                     seq: 0,
                     r#type: "response",
                     request_seq: req.seq,
                     success: true,
                     command: "setExceptionBreakpoints",
                     message: None,
                     body: None,
                 };
                 write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                 // Fallback: some clients may delay 'launch' — try to initialize from env here if not yet initialized
                 if state.is_none() {
                     if let Ok(db_path) = std::env::var("TRACE_DB_PATH") {
                         match Connection::open(&db_path) {
                             Ok(conn) => {
                                 match load_events(&conn) {
                                     Ok(events) => {
                                         state = Some(State::new(events));
                                         log_output(
                                             &mut stdout,
                                             log_enabled,
                                             &format!("setExceptionBreakpoints: loaded from TRACE_DB_PATH={}", db_path),
                                         );
                                         // Immediately report stopped so client can query stack/vars,
                                         // even if configurationDone hasn't been seen yet.
                                         if !stopped_once {
                                             send_stopped(&mut stdout, "entry")?;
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
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "setBreakpoints",
                    message: None,
                    body: Some(json!({"breakpoints": reply_bps})),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("setBreakpoints file={} count={}", file, count),
                );
            }
            "continue" => {
                let stop = {
                    let st = state.as_mut().unwrap();
                    st.continue_to_next_breakpoint()
                };
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: "continue",
                    message: None,
                    body: Some(json!({"allThreadsContinued": true})),
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(
                    &mut stdout,
                    log_enabled,
                    &format!("continue stop_at={:?}", stop),
                );
                if stop.is_some() {
                    send_stopped(&mut stdout, "breakpoint")?;
                } else {
                    send_event(&mut stdout, "terminated", json!({}))?;
                }
            }
            "next" => {
                let ok = state.as_mut().unwrap().step_next();
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: ok,
                    command: "next",
                    message: None,
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(&mut stdout, log_enabled, &format!("next ok={}", ok));
                if ok {
                    send_stopped(&mut stdout, "step")?;
                } else {
                    send_event(&mut stdout, "terminated", json!({}))?;
                }
            }
            "stepIn" => {
                let ok = state.as_mut().unwrap().step_in();
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: ok,
                    command: "stepIn",
                    message: None,
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(&mut stdout, log_enabled, &format!("stepIn ok={}", ok));
                if ok {
                    send_stopped(&mut stdout, "step")?;
                } else {
                    send_event(&mut stdout, "terminated", json!({}))?;
                }
            }
            "stepOut" => {
                let ok = state.as_mut().unwrap().step_out();
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: ok,
                    command: "stepOut",
                    message: None,
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(&mut stdout, log_enabled, &format!("stepOut ok={}", ok));
                if ok {
                    send_stopped(&mut stdout, "step")?;
                } else {
                    send_event(&mut stdout, "terminated", json!({}))?;
                }
            }
            "disconnect" | "terminate" => {
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: true,
                    command: &req.command,
                    message: None,
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
                log_output(&mut stdout, log_enabled, "disconnect/terminate");
                break;
            }
            _ => {
                let resp = Response {
                    seq: 0,
                    r#type: "response",
                    request_seq: req.seq,
                    success: false,
                    command: &req.command,
                    message: Some("unsupported"),
                    body: None,
                };
                write_msg(&mut stdout, &serde_json::to_value(resp)?)?;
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
