//! trace-collector — the language-agnostic collector daemon (multi-language
//! Phase 3). It ingests the NDJSON wire format (see docs/wire-format-v1.md) from
//! stdin or a Unix socket and writes the shared storage schema (schema v1), so
//! any language's SDK can feed the same debugger/UI.
//!
//!   # pipe one process:
//!   my-app-emitting-ndjson | trace-collector --db trace.db
//!
//!   # or run as a daemon several processes connect to:
//!   trace-collector --db trace.db --socket /tmp/trace.sock
use clap::Parser;
use crossbeam_channel::{Receiver, Sender, bounded};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

#[derive(Parser, Debug)]
#[command(version, about = "Ingest the trace wire format into a SQLite trace database")]
struct Args {
    /// Output SQLite trace database.
    #[arg(long, default_value = "trace.db")]
    db: String,
    /// Listen on this Unix socket (each connection is a session). If omitted,
    /// read a single NDJSON stream from stdin.
    #[arg(long)]
    socket: Option<String>,
}

/// One wire message. `t` is the discriminator; unknown variants are ignored.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Msg {
    Hello {
        #[serde(default)]
        schema_version: i64,
        producer: Option<String>,
        source_root: Option<String>,
    },
    SpanOpen {
        span: i64,
        parent: Option<i64>,
        name: Option<String>,
        file: Option<String>,
        line: Option<i64>,
        module: Option<String>,
        #[serde(default)]
        fields: Value,
        #[serde(deserialize_with = "de_nanos")]
        ts: i64,
    },
    SpanClose {
        span: i64,
        #[serde(deserialize_with = "de_nanos")]
        ts: i64,
    },
    Event {
        span: Option<i64>,
        level: String,
        message: String,
        file: Option<String>,
        line: Option<i64>,
        module: Option<String>,
        #[serde(default)]
        fields: Value,
        #[serde(deserialize_with = "de_nanos")]
        ts: i64,
    },
    #[serde(other)]
    Unknown,
}

fn fields_json(v: &Value) -> String {
    if v.is_null() { "{}".to_string() } else { v.to_string() }
}

/// Resolve a recorded path against the session's `source_root` so the database
/// stores absolute paths (see the same reasoning in the library's writer).
fn absolute_source(
    cache: &mut HashMap<(u64, String), String>,
    roots: &HashMap<u64, String>,
    session: u64,
    file: Option<String>,
) -> Option<String> {
    let file = file?;
    let key = (session, file.clone());
    if let Some(hit) = cache.get(&key) {
        return Some(hit.clone());
    }
    let root = roots.get(&session).cloned().unwrap_or_default();
    let p = std::path::Path::new(&file);
    let joined = if p.is_absolute() || root.is_empty() {
        p.to_path_buf()
    } else {
        std::path::Path::new(&root).join(p)
    };
    let abs = joined
        .canonicalize()
        .unwrap_or(joined)
        .to_string_lossy()
        .into_owned();
    cache.insert(key, abs.clone());
    Some(abs)
}

/// Accept a nanosecond timestamp as a JSON number OR a decimal string. int64
/// nanos exceed JS's safe-integer range, so JS SDKs (and OTLP/JSON) send strings.
fn de_nanos<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0))
}

/// The single SQLite writer. Owns the connection and the session-local -> global
/// span id map, so several sessions can write one database without id clashes.
fn writer_loop(db: &str, rx: Receiver<(u64, Msg)>) -> rusqlite::Result<()> {
    let conn = Connection::open(db)?;
    conn.pragma_update(None, "journal_mode", &"WAL")?;
    conn.pragma_update(None, "synchronous", &"NORMAL")?;
    conn.execute_batch(trace_debugger::SCHEMA_SQL)?;

    let mut ins_span = conn.prepare(
        "INSERT OR REPLACE INTO spans(id,parent_id,name,file,line,module,fields_json,ts_start_ns,ts_end_ns)
         VALUES(?,?,?,?,?,?,?,?,NULL)",
    )?;
    let mut end_span = conn.prepare("UPDATE spans SET ts_end_ns=? WHERE id=?")?;
    let mut ins_event = conn.prepare(
        "INSERT INTO events(span_id,level,message,file,line,module,fields_json,ts_ns)
         VALUES(?,?,?,?,?,?,?,?)",
    )?;
    let mut set_meta = conn.prepare("INSERT OR REPLACE INTO meta(key,value) VALUES(?,?)")?;

    // Seed the global span counter past whatever the database already holds.
    // Restarting the daemon against an existing trace must not reuse ids: spans
    // are written with INSERT OR REPLACE, so reusing them would overwrite the
    // earlier run's spans while its events still referenced those ids.
    let mut next_global: i64 = conn
        .query_row("SELECT IFNULL(MAX(id), 0) + 1 FROM spans", [], |r| r.get(0))
        .unwrap_or(1);
    let mut map: HashMap<(u64, i64), i64> = HashMap::new();
    let mut meta_written = false;
    // Per-session source root (from `hello`) plus a resolved-path cache, so the
    // database holds absolute paths and consumers never need a working directory.
    let mut roots: HashMap<u64, String> = HashMap::new();
    let mut paths: HashMap<(u64, String), String> = HashMap::new();
    // Companion .log, written in lockstep with the events table.
    let mut log = trace_debugger::LogWriter::open(db, &conn)
        .map_err(|e| rusqlite::Error::InvalidPath(format!("log: {e}").into()))?;

    while let Ok((session, msg)) = rx.recv() {
        match msg {
            Msg::Hello { schema_version, producer, source_root } => {
                if let Some(root) = source_root.clone() {
                    log.set_root(&root);
                    roots.insert(session, root);
                }
                if !meta_written {
                    set_meta.execute(params!["schema_version", schema_version.to_string()])?;
                    if let Some(p) = producer {
                        set_meta.execute(params!["producer", p])?;
                    }
                    if let Some(s) = source_root {
                        set_meta.execute(params!["source_root", s])?;
                    }
                    meta_written = true;
                }
            }
            Msg::SpanOpen { span, parent, name, file, line, module, fields, ts } => {
                let gid = next_global;
                next_global += 1;
                map.insert((session, span), gid);
                let pgid = parent.and_then(|p| map.get(&(session, p)).copied());
                let file = absolute_source(&mut paths, &roots, session, file);
                ins_span.execute(params![
                    gid, pgid, name, file, line, module, fields_json(&fields), ts
                ])?;
            }
            Msg::SpanClose { span, ts } => {
                if let Some(&gid) = map.get(&(session, span)) {
                    end_span.execute(params![ts, gid])?;
                }
            }
            Msg::Event { span, level, message, file, line, module, fields, ts } => {
                let sgid = span.and_then(|s| map.get(&(session, s)).copied());
                let file = absolute_source(&mut paths, &roots, session, file);
                let fields_str = fields_json(&fields);
                ins_event.execute(params![
                    sgid, level, message, file, line, module, fields_str, ts
                ])?;
                // Same event, same order, into the companion log.
                let event_id = conn.last_insert_rowid();
                let _ = log.append(event_id, ts, &level, file.as_deref(), line, &message, &fields_str);
            }
            Msg::Unknown => {}
        }
    }
    Ok(())
}

/// Parse one NDJSON stream into the writer channel. Malformed lines are skipped.
fn handle_stream<R: BufRead>(reader: R, session: u64, tx: Sender<(u64, Msg)>) {
    let mut skipped = 0u64;
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Msg>(line) {
            Ok(msg) => {
                if tx.send((session, msg)).is_err() {
                    break;
                }
            }
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        eprintln!("trace-collector: session {session} skipped {skipped} malformed line(s)");
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let (tx, rx) = bounded::<(u64, Msg)>(1 << 16);
    let db = args.db.clone();
    let writer = thread::spawn(move || writer_loop(&db, rx));

    match args.socket {
        Some(path) => {
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path)?;
            println!("trace-collector listening on {path} -> {}", args.db);
            let session = Arc::new(AtomicU64::new(1));
            for stream in listener.incoming() {
                let stream = stream?;
                let tx = tx.clone();
                let sid = session.fetch_add(1, Ordering::Relaxed);
                thread::spawn(move || handle_stream(BufReader::new(stream), sid, tx));
            }
        }
        None => {
            let stdin = std::io::stdin();
            handle_stream(stdin.lock(), 0, tx.clone());
        }
    }

    drop(tx);
    writer.join().expect("writer thread panicked")?;
    Ok(())
}
