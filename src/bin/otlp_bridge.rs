//! otlp-bridge — an OpenTelemetry (OTLP/HTTP + JSON) receiver that writes the
//! shared storage schema (schema v1). Point any OTel SDK's OTLP/HTTP exporter at
//! it and its traces + logs become a debuggable trace database — no bespoke SDK
//! (multi-language Phase 4). See docs/scaling-languages.md.
//!
//!   otlp-bridge --db trace.db --port 4318
//!   # exporter endpoint: http://localhost:4318  (/v1/traces, /v1/logs)
//!
//! Scope: OTLP/HTTP with JSON encoding (`application/json`). Spans map via
//! traceId+spanId (with parentSpanId); logs correlate to spans via their
//! trace/span ids. Source location comes from the `code.*` semantic attributes.
use axum::{Json, Router, extract::State, routing::post};
use clap::Parser;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

#[derive(Parser, Debug)]
#[command(version, about = "OTLP/HTTP -> SQLite trace bridge")]
struct Args {
    #[arg(long, default_value = "trace.db")]
    db: String,
    /// OTLP/HTTP port (the OTel default is 4318).
    #[arg(long, default_value_t = 4318)]
    port: u16,
}

struct Db {
    conn: Connection,
    /// (traceId, spanId) -> global span id, interned on first sight from either
    /// a span or a log, so out-of-order batches still correlate.
    ids: HashMap<(String, String), i64>,
    next: i64,
    meta_written: bool,
    /// Companion .log, written in lockstep with the events table.
    log: trace_debugger::LogWriter,
}

impl Db {
    fn intern(&mut self, trace: &str, span: &str) -> i64 {
        if let Some(&g) = self.ids.get(&(trace.to_string(), span.to_string())) {
            return g;
        }
        let g = self.next;
        self.next += 1;
        self.ids.insert((trace.to_string(), span.to_string()), g);
        g
    }

    fn ensure_meta(&mut self) {
        if self.meta_written {
            return;
        }
        let root = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut set = self
            .conn
            .prepare("INSERT OR REPLACE INTO meta(key,value) VALUES(?,?)")
            .unwrap();
        let _ = set.execute(params!["schema_version", trace_debugger::SCHEMA_VERSION.to_string()]);
        let _ = set.execute(params!["producer", "otlp-bridge/0.1"]);
        let _ = set.execute(params!["source_root", root]);
        self.meta_written = true;
    }
}

type Shared = Arc<Mutex<Db>>;

/// Unwrap an OTLP AnyValue ({stringValue|intValue|boolValue|doubleValue}) to JSON.
fn any_value(v: &Value) -> Value {
    if let Some(s) = v.get("stringValue") {
        return s.clone();
    }
    if let Some(i) = v.get("intValue") {
        // JSON encodes int64 as a string
        return i
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .map(Value::from)
            .unwrap_or_else(|| i.clone());
    }
    if let Some(b) = v.get("boolValue") {
        return b.clone();
    }
    if let Some(d) = v.get("doubleValue") {
        return d.clone();
    }
    Value::Null
}

/// Pull `code.*` location out of an OTLP attribute list; the rest become fields.
fn attributes(attrs: &Value) -> (String, Option<String>, Option<i64>, Option<String>) {
    let mut fields = Map::new();
    let (mut file, mut line, mut func) = (None, None, None);
    if let Some(arr) = attrs.as_array() {
        for a in arr {
            let key = a["key"].as_str().unwrap_or("");
            let val = any_value(&a["value"]);
            match key {
                "code.filepath" | "code.file.path" => file = val.as_str().map(str::to_string),
                "code.lineno" | "code.line.number" => {
                    line = val.as_i64().or_else(|| val.as_str().and_then(|s| s.parse().ok()))
                }
                "code.function" | "code.function.name" => func = val.as_str().map(str::to_string),
                _ => {
                    fields.insert(key.to_string(), val);
                }
            }
        }
    }
    (Value::Object(fields).to_string(), file, line, func)
}

fn nanos(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

fn severity(rec: &Value) -> String {
    if let Some(t) = rec.get("severityText").and_then(|v| v.as_str()) {
        let u = t.to_uppercase();
        if u.starts_with("WARN") { return "WARN".into(); }
        if u.starts_with("ERR") || u.starts_with("FATAL") { return "ERROR".into(); }
        if u.starts_with("DEBUG") { return "DEBUG".into(); }
        if u.starts_with("TRACE") { return "TRACE".into(); }
        if u.starts_with("INFO") { return "INFO".into(); }
    }
    match nanos(rec.get("severityNumber").unwrap_or(&Value::Null)) {
        1..=4 => "TRACE",
        5..=8 => "DEBUG",
        13..=16 => "WARN",
        17..=24 => "ERROR",
        _ => "INFO",
    }
    .into()
}

async fn traces(State(db): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let mut db = db.lock().unwrap();
    db.ensure_meta();
    let ins = "INSERT OR REPLACE INTO spans(id,parent_id,name,file,line,module,fields_json,ts_start_ns,ts_end_ns) VALUES(?,?,?,?,?,?,?,?,?)";
    for rs in body["resourceSpans"].as_array().into_iter().flatten() {
        for ss in rs["scopeSpans"].as_array().into_iter().flatten() {
            for sp in ss["spans"].as_array().into_iter().flatten() {
                let trace = sp["traceId"].as_str().unwrap_or("");
                let span = sp["spanId"].as_str().unwrap_or("");
                if span.is_empty() {
                    continue;
                }
                let gid = db.intern(trace, span);
                let parent = sp["parentSpanId"].as_str().unwrap_or("");
                let pgid = if parent.is_empty() { None } else { Some(db.intern(trace, parent)) };
                let (fields, file, line, func) = attributes(&sp["attributes"]);
                let name = sp["name"].as_str().map(str::to_string).or(func);
                let start = nanos(&sp["startTimeUnixNano"]);
                let end = nanos(&sp["endTimeUnixNano"]);
                let _ = db.conn.execute(
                    ins,
                    params![gid, pgid, name, file, line, Option::<String>::None, fields,
                            start, if end == 0 { None } else { Some(end) }],
                );
            }
        }
    }
    Json(json!({"partialSuccess": {}}))
}

async fn logs(State(db): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let mut db = db.lock().unwrap();
    db.ensure_meta();
    let ins = "INSERT INTO events(span_id,level,message,file,line,module,fields_json,ts_ns) VALUES(?,?,?,?,?,?,?,?)";
    for rl in body["resourceLogs"].as_array().into_iter().flatten() {
        for sl in rl["scopeLogs"].as_array().into_iter().flatten() {
            for rec in sl["logRecords"].as_array().into_iter().flatten() {
                let trace = rec["traceId"].as_str().unwrap_or("");
                let span = rec["spanId"].as_str().unwrap_or("");
                let span_id = if span.is_empty() { None } else { Some(db.intern(trace, span)) };
                let (fields, file, line, _) = attributes(&rec["attributes"]);
                let level = severity(rec);
                let message = rec["body"]["stringValue"].as_str().unwrap_or("").to_string();
                let ts = nanos(&rec["timeUnixNano"]);
                let _ = db.conn.execute(
                    ins,
                    params![span_id, level, message, &file, line, Option::<String>::None, &fields, ts],
                );
                let event_id = db.conn.last_insert_rowid();
                let _ = db
                    .log
                    .append(event_id, ts, &level, file.as_deref(), line, &message, &fields);
            }
        }
    }
    Json(json!({"partialSuccess": {}}))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let conn = Connection::open(&args.db)?;
    conn.pragma_update(None, "journal_mode", &"WAL")?;
    conn.pragma_update(None, "synchronous", &"NORMAL")?;
    conn.execute_batch(trace_debugger::SCHEMA_SQL)?;
    // Seed past existing spans: restarting the bridge against an existing trace
    // must not reuse ids, or INSERT OR REPLACE would overwrite the earlier run's
    // spans while its logs still referenced those ids.
    let next: i64 = conn
        .query_row("SELECT IFNULL(MAX(id), 0) + 1 FROM spans", [], |r| r.get(0))
        .unwrap_or(1);
    let log = trace_debugger::LogWriter::open(&args.db, &conn)?;
    let shared: Shared = Arc::new(Mutex::new(Db {
        conn,
        ids: HashMap::new(),
        next,
        meta_written: false,
        log,
    }));

    let app = Router::new()
        .route("/v1/traces", post(traces))
        .route("/v1/logs", post(logs))
        .with_state(shared);

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    println!("otlp-bridge on http://{addr} (/v1/traces, /v1/logs) -> {}", args.db);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
