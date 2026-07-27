use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use rusqlite::{Connection, params};
use serde_json::json;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::{collections::HashMap, sync::Arc, thread};
use tracing::Level;
use tracing_core::{Event, Field, Subscriber, span};
use tracing_subscriber::{Layer, layer::Context, layer::SubscriberExt, registry::LookupSpan};

#[derive(thiserror::Error, Debug)]
pub enum TraceError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Storage schema version this build produces and understands. See
/// `schema/schema_v1.sql` and `schema/README.md`.
pub const SCHEMA_VERSION: i64 = 1;

/// Identifier recorded in `meta.producer`.
pub const PRODUCER: &str = concat!("rust-tracing/", env!("CARGO_PKG_VERSION"));

/// The canonical schema DDL (single source of truth, shared with other collectors).
pub const SCHEMA_SQL: &str = include_str!("../schema/schema_v1.sql");

/// Read a `meta` value from a trace database. Returns `None` if the key — or the
/// whole `meta` table (a pre-versioning "legacy" trace) — is absent.
pub fn read_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

// ---------------------------------------------------------------------------
// Companion .log file
//
// Every collector writes the trace database AND a plain-text `.log` beside it,
// in the same step, so the two can never drift. The join between them is
// positional: **line N of the log is event id N**. That single invariant is what
// lets an editor treat the log as the document (go-to-source, colors, folding)
// while the database backs the richer views (fields, spans, stepping).
//
// Keeping the invariant means a log line must never contain a newline, and the
// log must be rebuilt from the database whenever it could be out of step.
// ---------------------------------------------------------------------------

/// The companion log path for a trace database (`trace.db` -> `trace.log`).
pub fn log_path_for(db_path: &str) -> std::path::PathBuf {
    std::path::Path::new(db_path).with_extension("log")
}

/// Resolve a recorded source path to an absolute, canonical one.
///
/// `tracing` reports paths as written in the source — relative to the package
/// root (`src/board.rs`). Storing them that way makes every consumer re-derive
/// the root, and each gets it slightly differently: the debugger used the launch
/// configuration's `cwd`, so opening a frame failed whenever that wasn't exactly
/// the directory the program ran in. Resolving once, here, means the database is
/// self-contained and every consumer just opens the path.
///
/// Results are cached: the same handful of files recur across every event, and
/// canonicalize() is a syscall.
fn absolute_source(
    cache: &mut HashMap<String, String>,
    root: &str,
    file: Option<String>,
) -> Option<String> {
    let file = file?;
    if let Some(hit) = cache.get(&file) {
        return Some(hit.clone());
    }
    let p = std::path::Path::new(&file);
    let joined = if p.is_absolute() || root.is_empty() {
        p.to_path_buf()
    } else {
        std::path::Path::new(root).join(p)
    };
    // Fall back to the joined path if the file isn't there (a macro-expanded or
    // generated location) — better a best-effort path than none.
    let abs = joined
        .canonicalize()
        .unwrap_or(joined)
        .to_string_lossy()
        .into_owned();
    cache.insert(file, abs.clone());
    Some(abs)
}

/// Collapse to a single line: the line<->id mapping breaks if a record's text
/// spans lines.
fn one_line(s: &str) -> String {
    if s.contains('\n') || s.contains('\r') {
        s.replace('\r', "\\r").replace('\n', "\\n")
    } else {
        s.to_string()
    }
}

/// How much of a message to keep on a log line before summarising.
const LOG_MESSAGE_WIDTH: usize = 200;

/// Summarise a message for the log line. Multi-line output (a rendered board, a
/// pretty-printed struct) would otherwise become one unreadable escaped blob, so
/// the log keeps the first line — usually the label the value was printed under —
/// and marks that there is more. The database always holds the full text, which
/// is what the debugger and web UI show.
fn log_message(s: &str) -> String {
    let mut first = s.lines().next().unwrap_or("").trim_end().to_string();
    let truncated = first.chars().count() > LOG_MESSAGE_WIDTH;
    if truncated {
        first = first.chars().take(LOG_MESSAGE_WIDTH).collect();
    }
    if truncated || s.lines().count() > 1 {
        first.push_str(" …");
    }
    one_line(&first)
}

/// Render `fields_json` as `k=v` pairs (the `message` key duplicates the message).
fn inline_fields(fields_json: &str) -> String {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(fields_json)
    else {
        return String::new();
    };
    map.iter()
        .filter(|(k, _)| k.as_str() != "message")
        .map(|(k, v)| {
            let val = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            format!("{k}={}", one_line(&val))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One event as a single log line, e.g.
/// `2026-07-22T12:04:33.441Z  WARN   examples/demo.rs:38  gateway declined  code=insufficient_funds`
///
/// The `file:line` token is what an editor parses for go-to-source.
pub fn format_log_line(
    ts_ns: i64,
    level: &str,
    file: Option<&str>,
    line: Option<i64>,
    message: &str,
    fields_json: &str,
) -> String {
    let ts = chrono::DateTime::<chrono::Utc>::from_timestamp(
        ts_ns.div_euclid(1_000_000_000),
        ts_ns.rem_euclid(1_000_000_000) as u32,
    )
    .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
    .unwrap_or_else(|| "-".to_string());
    let loc = match (file, line) {
        (Some(f), Some(l)) => format!("{f}:{l}"),
        (Some(f), None) => f.to_string(),
        _ => "-".to_string(),
    };
    let mut s = format!("{ts}  {level:<5}  {loc}  {}", log_message(message));
    let fields = inline_fields(fields_json);
    if !fields.is_empty() {
        s.push_str("  ");
        s.push_str(&fields);
    }
    s
}

/// Shorten a stored path for display. The database keeps absolute paths so that
/// consumers are self-contained, but a log line repeating the full path is
/// unreadable — so the log shows it relative to the source root, which is what a
/// person (and the editor, resolving beside the log) wants to see.
fn short_path(root: &str, file: &str) -> String {
    if root.is_empty() {
        return file.to_string();
    }
    match std::path::Path::new(file).strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => file.to_string(),
    }
}

/// Appends one line per event to the companion `.log`, maintaining
/// "line N == event id N".
pub struct LogWriter {
    out: std::io::BufWriter<std::fs::File>,
    /// Paths under this root are written relative to it.
    root: String,
}

impl LogWriter {
    /// Create the log for `db_path`, backfilled from the events already in
    /// `conn`. Rebuilding (rather than appending blindly) is what keeps the
    /// invariant true when a database is reopened across runs.
    pub fn open(db_path: &str, conn: &Connection) -> Result<Self, TraceError> {
        use std::io::Write as _;
        let root = read_meta(conn, "source_root").unwrap_or_default();
        let file = std::fs::File::create(log_path_for(db_path))?;
        let mut out = std::io::BufWriter::new(file);
        let mut stmt = conn.prepare(
            "SELECT id, ts_ns, level, file, line, message, fields_json FROM events ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        let mut expected: i64 = 1;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            // Ids are normally contiguous from 1; pad if a row ever went missing
            // so later lines still land on their own id.
            while expected < id {
                writeln!(out)?;
                expected += 1;
            }
            let ts: i64 = r.get(1)?;
            let level: String = r.get(2)?;
            let file: Option<String> = r.get(3)?;
            let line: Option<i64> = r.get(4)?;
            let message: String = r.get(5)?;
            let fields: String = r.get(6)?;
            let shown = file.as_deref().map(|f| short_path(&root, f));
            writeln!(
                out,
                "{}",
                format_log_line(ts, &level, shown.as_deref(), line, &message, &fields)
            )?;
            expected = id + 1;
        }
        out.flush()?;
        Ok(Self { out, root })
    }

    /// Set the root that log paths are shown relative to. The collector learns it
    /// from a session's `hello`, which arrives after the log is opened.
    pub fn set_root(&mut self, root: &str) {
        if self.root.is_empty() {
            self.root = root.to_string();
        }
    }

    /// Append the line for the event just inserted. Flushed per line so the log
    /// can be tailed live while the program runs.
    pub fn append(
        &mut self,
        ts_ns: i64,
        level: &str,
        file: Option<&str>,
        line: Option<i64>,
        message: &str,
        fields_json: &str,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let shown = file.map(|f| short_path(&self.root, f));
        writeln!(
            self.out,
            "{}",
            format_log_line(ts_ns, level, shown.as_deref(), line, message, fields_json)
        )?;
        self.out.flush()
    }
}

#[derive(Debug, Clone)]
pub struct TraceLayer {
    tx: Sender<Msg>,
    // local map from tracing span::Id -> u64 row id
    map: Arc<Mutex<HashMap<span::Id, i64>>>,
    // monotonic source of span row ids; must never decrease (span::Id values are
    // recycled by the registry, and closed spans leave `map`, so deriving an id
    // from `map.len()` collides and clobbers rows via INSERT OR REPLACE)
    next_id: Arc<AtomicI64>,
}

#[derive(Debug)]
enum Msg {
    SpanStart {
        id: i64,
        parent_id: Option<i64>,
        name: String,
        file: Option<String>,
        line: Option<u32>,
        module: Option<String>,
        fields: serde_json::Value,
        ts_ns: i64,
    },
    SpanEnd {
        id: i64,
        ts_ns: i64,
    },
    Event {
        span_id: Option<i64>,
        level: String,
        message: String,
        file: Option<String>,
        line: Option<u32>,
        module: Option<String>,
        fields: serde_json::Value,
        ts_ns: i64,
    },
    /// Barrier: the writer acks once it reaches this message, which (the channel
    /// being FIFO) means everything sent before it has been written.
    Flush(Sender<()>),
}

impl TraceLayer {
    pub fn new(
        db_path: &str,
    ) -> Result<(Self, thread::JoinHandle<Result<(), TraceError>>), TraceError> {
        let (tx, rx) = bounded::<Msg>(1024 * 8);
        let db_path = db_path.to_string();
        let handle = thread::spawn(move || -> Result<(), TraceError> {
            let conn = Connection::open(&db_path)?;
            conn.pragma_update(None, "journal_mode", &"WAL")?;
            conn.pragma_update(None, "synchronous", &"NORMAL")?;
            // Apply the shared, versioned schema (single source of truth).
            conn.execute_batch(SCHEMA_SQL)?;
            // Record run metadata so consumers can version-check and resolve sources.
            let source_root = std::env::current_dir()
                .and_then(|p| p.canonicalize())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            {
                let source_root = source_root.clone();
                let created_at = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
                let mut set_meta =
                    conn.prepare("INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)")?;
                set_meta.execute(params!["schema_version", SCHEMA_VERSION.to_string()])?;
                set_meta.execute(params!["producer", PRODUCER])?;
                set_meta.execute(params!["source_root", source_root])?;
                set_meta.execute(params!["created_at", created_at.to_string()])?;
            }

            let mut insert_span = conn.prepare(
                "INSERT OR REPLACE INTO spans (id,parent_id,name,file,line,module,fields_json,ts_start_ns,ts_end_ns)
                 VALUES(?,?,?,?,?,?,?,?,?)",
            )?;
            let mut update_span_end = conn.prepare("UPDATE spans SET ts_end_ns=? WHERE id=?")?;
            let mut insert_event = conn.prepare(
                "INSERT INTO events (span_id,level,message,file,line,module,fields_json,ts_ns)
                 VALUES(?,?,?,?,?,?,?,?)",
            )?;
            // Companion .log, written in lockstep with the events table.
            let mut log = LogWriter::open(&db_path, &conn)?;
            // Recorded path -> absolute path, so consumers never need the cwd.
            let mut paths: HashMap<String, String> = HashMap::new();

            while let Ok(msg) = rx.recv() {
                match msg {
                    Msg::SpanStart {
                        id,
                        parent_id,
                        name,
                        file,
                        line,
                        module,
                        fields,
                        ts_ns,
                    } => {
                        let file = absolute_source(&mut paths, &source_root, file);
                        insert_span.execute(params![
                            id,
                            parent_id,
                            name,
                            file,
                            line.map(|x| x as i64),
                            module,
                            fields.to_string(),
                            ts_ns,
                            rusqlite::types::Null,
                        ])?;
                    }
                    Msg::SpanEnd { id, ts_ns } => {
                        update_span_end.execute(params![ts_ns, id])?;
                    }
                    Msg::Event {
                        span_id,
                        level,
                        message,
                        file,
                        line,
                        module,
                        fields,
                        ts_ns,
                    } => {
                        let file = absolute_source(&mut paths, &source_root, file);
                        let line_no = line.map(|x| x as i64);
                        let fields_str = fields.to_string();
                        insert_event.execute(params![
                            span_id,
                            level,
                            message,
                            file,
                            line_no,
                            module,
                            fields_str,
                            ts_ns,
                        ])?;
                        // Same event, same order, into the companion log.
                        log.append(
                            ts_ns,
                            &level,
                            file.as_deref(),
                            line_no,
                            &message,
                            &fields_str,
                        )?;
                    }
                    Msg::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
            Ok(())
        });

        // Expose the writer and the span map to the free-standing print-capture
        // path (tprintln!), which has no access to the subscriber/layer instance.
        // Sharing the map is what lets a captured print carry the span it was
        // printed from, so prints get the same call stack as tracing events.
        let map = Arc::new(Mutex::new(HashMap::new()));
        let _ = PRINT_SINK.set(tx.clone());
        let _ = PRINT_SPANS.set(map.clone());

        Ok((
            Self {
                tx,
                map,
                next_id: Arc::new(AtomicI64::new(1)),
            },
            handle,
        ))
    }

    fn now_ns() -> i64 {
        // chrono::Utc::now().timestamp_nanos_opt() is stable and monotonic enough for tracing
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    }
}

struct JsonVisitor {
    map: serde_json::Map<String, serde_json::Value>,
    message: Option<String>,
}
impl JsonVisitor {
    fn new() -> Self {
        Self {
            map: serde_json::Map::new(),
            message: None,
        }
    }
    fn finish(self) -> serde_json::Value {
        serde_json::Value::Object(self.map)
    }
    fn message_string(&self) -> Option<String> {
        self.message.clone()
    }
}

impl tracing_core::field::Visit for JsonVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let s = format!("{:?}", value);
        if field.name() == "message" {
            self.message = Some(s.clone());
        }
        self.map.insert(field.name().to_string(), json!(s));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        }
        self.map.insert(field.name().to_string(), json!(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.map.insert(field.name().to_string(), json!(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.map.insert(field.name().to_string(), json!(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.map.insert(field.name().to_string(), json!(value));
    }
}

impl<S> Layer<S> for TraceLayer
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let parent_row_id = ctx.lookup_current().and_then(|s| {
            let map = self.map.lock();
            let sid = s.id();
            map.get(&sid).copied()
        });
        // assign a stable, unique row id for this span
        let row_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.map.lock().insert(id.clone(), row_id);

        let mut fields = JsonVisitor::new();
        attrs.record(&mut fields);

        let meta = attrs.metadata();
        let ts_ns = Self::now_ns();
        let _ = self.tx.send(Msg::SpanStart {
            id: row_id,
            parent_id: parent_row_id,
            name: meta.name().to_string(),
            file: meta.file().map(|s| s.to_string()),
            line: meta.line(),
            module: meta.module_path().map(|s| s.to_string()),
            fields: fields.finish(),
            ts_ns,
        });
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, _ctx: Context<'_, S>) {
        // Update span fields if needed (left as an exercise for v2)
        let _ = (id, values); // no-op; could send a SpanUpdate message
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let scope = ctx.lookup_current();
        let span_id = scope.and_then(|s| {
            let map = self.map.lock();
            let sid = s.id();
            map.get(&sid).copied()
        });

        let mut fields = JsonVisitor::new();
        event.record(&mut fields);
        let meta = event.metadata();

        let level = match *meta.level() {
            Level::ERROR => "ERROR",
            Level::WARN => "WARN",
            Level::INFO => "INFO",
            Level::DEBUG => "DEBUG",
            Level::TRACE => "TRACE",
        };

        let message = fields
            .message_string()
            .unwrap_or_else(|| meta.name().to_string());
        let _ = self.tx.send(Msg::Event {
            span_id,
            level: level.to_string(),
            message,
            file: meta.file().map(|s| s.to_string()),
            line: meta.line(),
            module: meta.module_path().map(|s| s.to_string()),
            fields: fields.finish(),
            ts_ns: Self::now_ns(),
        });
    }

    fn on_close(&self, id: span::Id, _ctx: Context<'_, S>) {
        if let Some(row_id) = self.map.lock().remove(&id) {
            let _ = self.tx.send(Msg::SpanEnd {
                id: row_id,
                ts_ns: Self::now_ns(),
            });
        }
    }
}

/// Install the layer on the default subscriber. Returns a join handle to the writer thread.
pub fn init_tracing_to_sqlite(
    db_path: &str,
) -> Result<thread::JoinHandle<Result<(), TraceError>>, TraceError> {
    let (layer, handle) = TraceLayer::new(db_path)?;
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::set_global_default(subscriber).expect("set global subscriber");
    Ok(handle)
}

/// Keeps the writer thread alive for the process when using [`init_once`].
static WRITER: OnceLock<thread::JoinHandle<Result<(), TraceError>>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

/// Install the tracer once per process; later calls are no-ops.
///
/// The global subscriber can only be set once, but a test binary runs every test
/// in one process — so each test can call this and only the first one installs.
/// Pair with [`flush`] before a test ends, or trailing events are lost when the
/// process exits.
pub fn init_once(db_path: &str) {
    INIT.get_or_init(|| match init_tracing_to_sqlite(db_path) {
        Ok(handle) => {
            let _ = WRITER.set(handle);
        }
        Err(e) => eprintln!("trace_debugger: could not initialize tracing: {e}"),
    });
}

/// Wait until everything recorded so far has been written to the database and
/// log. Events are written on a background thread, so without this a process
/// that exits promptly (notably a test) can lose its last events.
pub fn flush() {
    let Some(tx) = PRINT_SINK.get() else { return };
    let (ack_tx, ack_rx) = bounded::<()>(1);
    if tx.send(Msg::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(5));
    }
}

// ---------------------------------------------------------------------------
// print! capture
//
// `println!`/`print!` carry no source location at runtime, so they can't be
// breakpointed by (file, line). `tprintln!`/`tprint!` are drop-in replacements
// that still write to stdout AND record an event carrying the call site's
// file/line (captured via `#[track_caller]`), so prints show up in the event
// stream and honor line breakpoints just like tracing events.
// ---------------------------------------------------------------------------

/// Writer handle for the print-capture path, set by `TraceLayer::new`.
static PRINT_SINK: OnceLock<Sender<Msg>> = OnceLock::new();

/// The layer's span::Id -> row id map, shared so a captured print can resolve the
/// span it was printed from (see `current_span_row_id`).
static PRINT_SPANS: OnceLock<Arc<Mutex<HashMap<span::Id, i64>>>> = OnceLock::new();

/// Row id of the span currently in scope, if any — the same span a `tracing`
/// event emitted here would be attributed to.
fn current_span_row_id() -> Option<i64> {
    let id = tracing::Span::current().id()?;
    let map = PRINT_SPANS.get()?;
    let guard = map.lock();
    guard.get(&id).copied()
}

/// Record a captured print as an event at the caller's source location.
/// No-op if tracing hasn't been initialized (so `tprintln!` degrades to a plain
/// `println!` when there's no database to write to).
#[track_caller]
pub fn capture_print(args: std::fmt::Arguments<'_>) {
    let Some(tx) = PRINT_SINK.get() else { return };
    let loc = std::panic::Location::caller();
    let _ = tx.send(Msg::Event {
        span_id: current_span_row_id(),
        level: "PRINT".to_string(),
        message: args.to_string(),
        file: Some(loc.file().to_string()),
        line: Some(loc.line()),
        module: None,
        fields: serde_json::json!({}),
        ts_ns: TraceLayer::now_ns(),
    });
}

/// Like `println!`, but also recorded as a breakpointable event (level `PRINT`).
#[macro_export]
macro_rules! tprintln {
    () => {{
        ::std::println!();
        $crate::capture_print(::core::format_args!(""));
    }};
    ($($arg:tt)*) => {{
        ::std::println!($($arg)*);
        $crate::capture_print(::core::format_args!($($arg)*));
    }};
}

/// Like `print!`, but also recorded as a breakpointable event (level `PRINT`).
#[macro_export]
macro_rules! tprint {
    ($($arg:tt)*) => {{
        ::std::print!($($arg)*);
        $crate::capture_print(::core::format_args!($($arg)*));
    }};
}
