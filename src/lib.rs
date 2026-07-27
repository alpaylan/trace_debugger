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
}

impl TraceLayer {
    pub fn new(
        db_path: &str,
    ) -> Result<(Self, thread::JoinHandle<Result<(), TraceError>>), TraceError> {
        let (tx, rx) = bounded::<Msg>(1024 * 8);
        let db_path = db_path.to_string();
        let handle = thread::spawn(move || -> Result<(), TraceError> {
            let conn = Connection::open(db_path)?;
            conn.pragma_update(None, "journal_mode", &"WAL")?;
            conn.pragma_update(None, "synchronous", &"NORMAL")?;
            // Apply the shared, versioned schema (single source of truth).
            conn.execute_batch(SCHEMA_SQL)?;
            // Record run metadata so consumers can version-check and resolve sources.
            {
                let source_root = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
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
                        insert_event.execute(params![
                            span_id,
                            level,
                            message,
                            file,
                            line.map(|x| x as i64),
                            module,
                            fields.to_string(),
                            ts_ns,
                        ])?;
                    }
                }
            }
            Ok(())
        });

        // Expose the writer to the free-standing print-capture path (tprintln!),
        // which has no access to the subscriber/layer instance.
        let _ = PRINT_SINK.set(tx.clone());

        Ok((
            Self {
                tx,
                map: Arc::new(Mutex::new(HashMap::new())),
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

/// Record a captured print as an event at the caller's source location.
/// No-op if tracing hasn't been initialized (so `tprintln!` degrades to a plain
/// `println!` when there's no database to write to).
#[track_caller]
pub fn capture_print(args: std::fmt::Arguments<'_>) {
    let Some(tx) = PRINT_SINK.get() else { return };
    let loc = std::panic::Location::caller();
    let _ = tx.send(Msg::Event {
        span_id: None,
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
