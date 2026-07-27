//! Protocol-conformance test for the `trace_dap` debug adapter.
//!
//! This is the external source of truth that the hand-rolled harness lacked: it
//! drives the REAL adapter binary through a full session, matches responses by
//! `request_seq` (the way VS Code does), validates EVERY emitted message against
//! the official DAP JSON schema *as it arrives*, and asserts the handshake
//! invariants that have bitten us (stdout carries only protocol, seq strictly
//! increases, the launch sequence completes, the call stack is reconstructed).
//!
//! Schema validation happens inside `read_message`, so a malformed message
//! (e.g. `requestSeq` instead of `request_seq`) fails immediately with a clear
//! error instead of hanging the request loop. A watchdog kills the adapter if it
//! ever stops responding, so a regression fails loudly rather than hanging CI.

use jsonschema::{Draft, Validator};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DAP_SCHEMA: &str = include_str!("fixtures/debugAdapterProtocol.json");

/// Build a validator for one DAP definition (e.g. "Response"), resolving the
/// schema's internal `#/definitions/...` references.
fn validator_for(def: &str) -> Validator {
    let doc: Value = serde_json::from_str(DAP_SCHEMA).expect("parse DAP schema");
    let schema = json!({
        "$ref": format!("#/definitions/{def}"),
        "definitions": doc["definitions"],
    });
    jsonschema::options()
        .with_draft(Draft::Draft4)
        .build(&schema)
        .expect("build validator")
}

/// A tiny trace database with a two-level span chain (outer -> inner) and two
/// events, so `stackTrace` has a real call stack to return.
fn build_fixture_db(path: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(trace_debugger::SCHEMA_SQL).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
        [trace_debugger::SCHEMA_VERSION.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO spans(id,parent_id,name,file,line,module,fields_json,ts_start_ns,ts_end_ns)
         VALUES (1,NULL,'outer','src/x.rs',10,NULL,'{}',1000,9000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO spans(id,parent_id,name,file,line,module,fields_json,ts_start_ns,ts_end_ns)
         VALUES (2,1,'inner','src/x.rs',20,NULL,'{\"k\":1}',2000,8000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events(span_id,level,message,file,line,module,fields_json,ts_ns)
         VALUES (2,'INFO','hello','src/x.rs',22,NULL,'{\"a\":1}',2500)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events(span_id,level,message,file,line,module,fields_json,ts_ns)
         VALUES (2,'INFO','world','src/x.rs',23,NULL,'{}',3000)",
        [],
    )
    .unwrap();
}

struct Dap {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<std::process::ChildStdout>,
    seq: i64,
    response_schema: Validator,
    event_schema: Validator,
    done: Arc<AtomicBool>,
    /// Every message received, in order.
    log: Vec<Value>,
}

impl Dap {
    fn spawn(cwd: &str) -> Self {
        // TRACE_DAP_LOG=1 deliberately exercises the logging path — a regression
        // that writes diagnostics to stdout would corrupt the protocol stream
        // and be caught by the "first message is the initialize response" check.
        let mut child = Command::new(env!("CARGO_BIN_EXE_trace_dap"))
            .current_dir(cwd)
            .env("TRACE_DAP_LOG", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn trace_dap");
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());

        // Watchdog: if the adapter stops responding, kill it so a blocked read
        // becomes a clean failure instead of a CI hang.
        let done = Arc::new(AtomicBool::new(false));
        let pid = child.id();
        let done_w = done.clone();
        std::thread::spawn(move || {
            for _ in 0..150 {
                std::thread::sleep(Duration::from_millis(100));
                if done_w.load(Ordering::Relaxed) {
                    return;
                }
            }
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        });

        Dap {
            child,
            stdin,
            reader,
            seq: 0,
            response_schema: validator_for("Response"),
            event_schema: validator_for("Event"),
            done,
            log: Vec::new(),
        }
    }

    fn send(&mut self, command: &str, arguments: Value) -> i64 {
        self.seq += 1;
        let seq = self.seq;
        let mut msg = json!({"seq": seq, "type": "request", "command": command});
        if !arguments.is_null() {
            msg["arguments"] = arguments;
        }
        let body = msg.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        self.stdin.flush().unwrap();
        seq
    }

    /// Read one framed protocol message, validate it against the DAP schema, and
    /// record it.
    fn read_message(&mut self) -> Value {
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).expect("read header");
            assert!(n != 0, "adapter closed stdout / stopped responding");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break; // end of headers
            }
            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                content_length = rest.trim().parse().unwrap();
            }
        }
        let mut buf = vec![0u8; content_length];
        self.reader.read_exact(&mut buf).expect("read body");
        let msg: Value = serde_json::from_slice(&buf).expect("parse message");

        // Validate the envelope against the official DAP schema as it arrives.
        match msg["type"].as_str() {
            Some("response") => assert!(
                self.response_schema.is_valid(&msg),
                "response violates DAP schema: {msg}"
            ),
            Some("event") => assert!(
                self.event_schema.is_valid(&msg),
                "event violates DAP schema: {msg}"
            ),
            other => panic!("unexpected message type {other:?}: {msg}"),
        }

        self.log.push(msg.clone());
        msg
    }

    /// Send a request and return the matching response, matched by `request_seq`
    /// exactly as a real DAP client does.
    fn request(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.send(command, arguments);
        loop {
            let m = self.read_message();
            if m["type"] == "response" && m["request_seq"].as_i64() == Some(seq) {
                return m;
            }
        }
    }
}

impl Drop for Dap {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn dap_session_conforms_to_schema_and_invariants() {
    let dir = std::env::temp_dir().join(format!("trace_dap_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().to_string();
    let db_path = dir.join("trace.db").to_string_lossy().to_string();
    let src_path = dir.join("src/x.rs").to_string_lossy().to_string();
    build_fixture_db(&db_path);

    let mut dap = Dap::spawn(&cwd);

    // --- Full launch handshake ---------------------------------------------
    let init = dap.request("initialize", json!({"adapterID": "trace"}));
    assert!(init["success"].as_bool().unwrap(), "initialize failed");

    // INVARIANT: nothing is emitted before the initialize response. A stray
    // stdout write (e.g. diagnostics) would land here and fail this.
    assert_eq!(dap.log[0]["type"], "response");
    assert_eq!(dap.log[0]["command"], "initialize");

    let launch = dap.request("launch", json!({"dbPath": db_path, "cwd": cwd}));
    assert!(launch["success"].as_bool().unwrap(), "launch failed: {launch}");

    dap.request(
        "setBreakpoints",
        json!({"source": {"path": src_path}, "breakpoints": [{"line": 23}]}),
    );
    dap.request("configurationDone", Value::Null);
    dap.request("threads", json!({}));

    // --- Call stack (event -> inner -> outer) ------------------------------
    let st = dap.request("stackTrace", json!({"threadId": 1}));
    let frames = st["body"]["stackFrames"].as_array().unwrap();
    assert!(frames.len() >= 3, "expected event + 2 spans, got {}", frames.len());
    let top_path = frames[0]["source"]["path"].as_str().unwrap();
    assert!(
        std::path::Path::new(top_path).is_absolute(),
        "frame source path must be absolute, got {top_path}"
    );
    let names: Vec<&str> = frames.iter().map(|f| f["name"].as_str().unwrap()).collect();
    assert!(names.iter().any(|n| *n == "inner"), "call stack missing 'inner': {names:?}");
    assert!(names.iter().any(|n| *n == "outer"), "call stack missing 'outer': {names:?}");

    // --- Scopes + variables for a span frame -------------------------------
    let span_frame = frames.iter().find(|f| f["name"] == "inner").unwrap();
    let scopes = dap.request("scopes", json!({"frameId": span_frame["id"]}));
    let scope0 = &scopes["body"]["scopes"].as_array().unwrap()[0];
    dap.request(
        "variables",
        json!({"variablesReference": scope0["variablesReference"]}),
    );

    // --- Stepping / continue-to-breakpoint ---------------------------------
    dap.request("next", json!({"threadId": 1}));

    // --- Reverse execution (the point of a replay debugger) ----------------
    assert_eq!(
        init["body"]["supportsStepBack"], true,
        "adapter must advertise supportsStepBack for VS Code to offer reverse stepping"
    );
    // Rewind to the start first, so the forward step below definitely moves.
    for _ in 0..4 {
        dap.request("stepBack", json!({"threadId": 1}));
    }
    let start = dap.request("stackTrace", json!({"threadId": 1}));
    let start_line = start["body"]["stackFrames"][0]["line"].clone();

    dap.request("next", json!({"threadId": 1}));
    let stepped = dap.request("stackTrace", json!({"threadId": 1}));
    assert_ne!(
        stepped["body"]["stackFrames"][0]["line"], start_line,
        "next should have moved off the first event"
    );

    dap.request("stepBack", json!({"threadId": 1}));
    let back = dap.request("stackTrace", json!({"threadId": 1}));
    assert_eq!(
        back["body"]["stackFrames"][0]["line"], start_line,
        "stepBack should undo the preceding step"
    );

    // Stepping back past the start must not end the session: unlike running off
    // the end, the beginning is a place you can step forward from again.
    for _ in 0..3 {
        dap.request("stepBack", json!({"threadId": 1}));
    }
    assert!(
        dap.request("threads", json!({}))["success"].as_bool().unwrap(),
        "session must survive stepping back past the first event"
    );
    dap.request("reverseContinue", json!({"threadId": 1}));

    dap.request("continue", json!({"threadId": 1}));
    dap.request("disconnect", json!({}));

    // --- Assertions over the whole session ---------------------------------
    let mut saw_initialized = false;
    let mut saw_stopped = false;
    let mut prev_seq = None;
    for m in &dap.log {
        let seq = m["seq"].as_i64().expect("every message has an integer seq");
        if let Some(p) = prev_seq {
            assert!(p < seq, "seq not strictly increasing near {seq}");
        }
        prev_seq = Some(seq);
        if m["type"] == "event" {
            match m["event"].as_str().unwrap() {
                "initialized" => saw_initialized = true,
                "stopped" => saw_stopped = true,
                _ => {}
            }
        }
    }

    assert!(saw_initialized, "no `initialized` event");
    assert!(saw_stopped, "no `stopped` event");

    let _ = std::fs::remove_dir_all(&dir);
}
