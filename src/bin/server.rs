use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use clap::Parser;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tower_http::{
    cors::{Any, CorsLayer},
    services::ServeDir,
    trace::TraceLayer,
};

#[derive(Parser, Debug)]
#[command(version, about = "Trace Debugger HTTP API")]
struct Args {
    /// Path to SQLite trace database (default: trace.db)
    #[arg(long, default_value = "trace.db")]
    db_path: String,
    /// Port to listen on (default: 3000)
    #[arg(long, default_value_t = 3000)]
    port: u16,
    /// Optional static dir to serve (e.g., web/dist)
    #[arg(long)]
    static_dir: Option<PathBuf>,
    /// Root that source files are resolved under and confined to. Defaults to
    /// the trace's `meta.source_root`, else the current directory.
    #[arg(long)]
    source_root: Option<PathBuf>,
}

#[derive(Clone)]
struct AppState {
    db_path: Arc<String>,
    fts_enabled: bool,
    /// Canonicalized jail for /api/source. Requests may not escape it.
    source_root: Arc<PathBuf>,
}

#[derive(Debug, Serialize)]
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

#[derive(Debug, Serialize)]
struct EventDetail {
    #[serde(flatten)]
    row: EventRow,
    fields: Value,
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    q: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Serialize)]
struct EventsResponse {
    items: Vec<EventRow>,
}

#[derive(Debug, Serialize)]
struct FilesResponse {
    files: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SourceResponse {
    path: String,
    lines: Vec<String>,
}

fn open_conn(state: &AppState) -> rusqlite::Result<Connection> {
    Connection::open(state.db_path.as_str())
}

/// Warn (non-fatal) if the database was written with a different schema version,
/// or predates schema versioning entirely.
fn check_schema(db_path: &str) {
    let conn = match Connection::open(db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warning: could not open db for schema check: {e}");
            return;
        }
    };
    match trace_debugger::read_meta(&conn, "schema_version").and_then(|v| v.parse::<i64>().ok()) {
        Some(v) if v == trace_debugger::SCHEMA_VERSION => {}
        Some(v) => eprintln!(
            "warning: trace db schema v{v} != supported v{} — some data may not display correctly",
            trace_debugger::SCHEMA_VERSION
        ),
        None => eprintln!(
            "warning: trace db has no schema metadata (legacy/pre-v{}); reading best-effort",
            trace_debugger::SCHEMA_VERSION
        ),
    }
}

fn map_event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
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
}

fn build_fts_match_query(term: &str) -> Option<String> {
    let tokens = term
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|t| t.len() >= 2)
        .take(8)
        .map(|t| format!("{t}*"))
        .collect::<Vec<_>>();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

fn ensure_search_index(db_path: &str) -> bool {
    let conn = match Connection::open(db_path) {
        Ok(conn) => conn,
        Err(e) => {
            eprintln!("search index disabled (open db failed): {e}");
            return false;
        }
    };

    if let Err(e) = conn.execute_batch(
        r#"
        CREATE VIRTUAL TABLE IF NOT EXISTS events_fts
        USING fts5(
          message,
          fields_json,
          level,
          file,
          content='events',
          content_rowid='id'
        );
        CREATE TRIGGER IF NOT EXISTS events_ai AFTER INSERT ON events BEGIN
          INSERT INTO events_fts(rowid, message, fields_json, level, file)
          VALUES (new.id, new.message, new.fields_json, new.level, new.file);
        END;
        CREATE TRIGGER IF NOT EXISTS events_ad AFTER DELETE ON events BEGIN
          INSERT INTO events_fts(events_fts, rowid, message, fields_json, level, file)
          VALUES ('delete', old.id, old.message, old.fields_json, old.level, old.file);
        END;
        CREATE TRIGGER IF NOT EXISTS events_au AFTER UPDATE ON events BEGIN
          INSERT INTO events_fts(events_fts, rowid, message, fields_json, level, file)
          VALUES ('delete', old.id, old.message, old.fields_json, old.level, old.file);
          INSERT INTO events_fts(rowid, message, fields_json, level, file)
          VALUES (new.id, new.message, new.fields_json, new.level, new.file);
        END;
        "#,
    ) {
        eprintln!("search index disabled (fts setup failed): {e}");
        return false;
    }

    // Always rebuild at startup. The triggers above only index rows written from
    // now on, so a trace recorded before the server started would otherwise never
    // be indexed — and its emptiness cannot be detected by counting rows: for an
    // external-content FTS5 table, `COUNT(*) FROM events_fts` reports the content
    // table's row count regardless of what is actually indexed, so the obvious
    // "is it in sync?" guard is always true and silently skips the backfill,
    // leaving every search returning nothing.
    if let Err(e) = conn.execute("INSERT INTO events_fts(events_fts) VALUES('rebuild')", []) {
        eprintln!("search index disabled (fts rebuild failed): {e}");
        return false;
    }

    true
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn list_events(
    State(state): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> Result<Json<EventsResponse>, (StatusCode, String)> {
    let conn = open_conn(&state).map_err(intern_err)?;
    let limit = q.limit.unwrap_or(200).min(2000);
    let offset = q.offset.unwrap_or(0);
    let limit_i64 = limit as i64;
    let offset_i64 = offset as i64;

    let rows = if let Some(term) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if state.fts_enabled {
            if let Some(fts_query) = build_fts_match_query(term) {
                let mut stmt = conn
                    .prepare(
                        "SELECT e.id, e.ts_ns, e.level, e.file, e.line, e.message, e.fields_json, e.span_id
                         FROM events e
                         JOIN events_fts ON events_fts.rowid = e.id
                         WHERE events_fts MATCH ?1
                         ORDER BY e.ts_ns
                         LIMIT ?2 OFFSET ?3",
                    )
                    .map_err(intern_err)?;
                stmt.query_map(params![fts_query, limit_i64, offset_i64], map_event_row)
                    .map_err(intern_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(intern_err)?
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
                         FROM events
                         WHERE (message LIKE '%' || ?1 || '%'
                                OR fields_json LIKE '%' || ?1 || '%'
                                OR level LIKE '%' || ?1 || '%'
                                OR file LIKE '%' || ?1 || '%')
                         ORDER BY ts_ns
                         LIMIT ?2 OFFSET ?3",
                    )
                    .map_err(intern_err)?;
                stmt.query_map(params![term, limit_i64, offset_i64], map_event_row)
                    .map_err(intern_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(intern_err)?
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
                     FROM events
                     WHERE (message LIKE '%' || ?1 || '%'
                            OR fields_json LIKE '%' || ?1 || '%'
                            OR level LIKE '%' || ?1 || '%'
                            OR file LIKE '%' || ?1 || '%')
                     ORDER BY ts_ns
                     LIMIT ?2 OFFSET ?3",
                )
                .map_err(intern_err)?;
            stmt.query_map(params![term, limit_i64, offset_i64], map_event_row)
                .map_err(intern_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(intern_err)?
        }
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
                 FROM events
                 ORDER BY ts_ns
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(intern_err)?;
        stmt.query_map(params![limit_i64, offset_i64], map_event_row)
            .map_err(intern_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(intern_err)?
    };
    Ok(Json(EventsResponse { items: rows }))
}

async fn get_event(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<EventDetail>, (StatusCode, String)> {
    let conn = open_conn(&state).map_err(intern_err)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
             FROM events WHERE id = ?",
        )
        .map_err(intern_err)?;
    let row = stmt
        .query_row(params![id], |r| {
            let fields_json: String = r.get(6)?;
            let fields: Value = serde_json::from_str(&fields_json).unwrap_or(Value::Null);
            Ok(EventDetail {
                row: EventRow {
                    id: r.get(0)?,
                    ts_ns: r.get(1)?,
                    level: r.get(2)?,
                    file: r.get(3)?,
                    line: r.get(4)?,
                    message: r.get(5)?,
                    fields_json,
                    span_id: r.get(7)?,
                },
                fields,
            })
        })
        .map_err(|e| (StatusCode::NOT_FOUND, format!("not found: {e}")))?;
    Ok(Json(row))
}

async fn list_files(
    State(state): State<AppState>,
) -> Result<Json<FilesResponse>, (StatusCode, String)> {
    let conn = open_conn(&state).map_err(intern_err)?;
    let mut stmt = conn
        .prepare("SELECT DISTINCT file FROM events WHERE file IS NOT NULL ORDER BY file")
        .map_err(intern_err)?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(intern_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(intern_err)?;
    Ok(Json(FilesResponse { files: rows }))
}

#[derive(Debug, Deserialize)]
struct SourceQuery {
    path: String,
}

/// Resolve a requested source path inside `root`, refusing anything that escapes
/// it. Events store paths relative to the trace's `source_root`, so relative
/// requests join the root (which is also what makes lookup work when the server
/// runs from a different directory than the traced program). Absolute requests
/// are allowed only if they already live under the root. Both are canonicalized
/// before the check so `..` and symlinks cannot break out.
fn resolve_source(root: &std::path::Path, requested: &str) -> Option<PathBuf> {
    let candidate = {
        let p = std::path::Path::new(requested);
        if p.is_absolute() { p.to_path_buf() } else { root.join(p) }
    };
    let real = candidate.canonicalize().ok()?;
    real.starts_with(root).then_some(real)
}

async fn get_source(
    State(state): State<AppState>,
    Query(q): Query<SourceQuery>,
) -> Result<Json<SourceResponse>, (StatusCode, String)> {
    let path = resolve_source(state.source_root.as_ref(), &q.path).ok_or((
        StatusCode::NOT_FOUND,
        "source not found under the trace's source root".to_string(),
    ))?;
    let content = std::fs::read_to_string(&path)
        .map_err(|e| (StatusCode::NOT_FOUND, format!("read source error: {e}")))?;
    let lines = content.lines().map(|s| s.to_string()).collect::<Vec<_>>();
    Ok(Json(SourceResponse {
        path: q.path,
        lines,
    }))
}

fn intern_err<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Args::parse();
    if let Ok(v) = std::env::var("TRACE_DB_PATH") {
        args.db_path = v;
    }
    if let Ok(v) = std::env::var("TRACE_HTTP_PORT") {
        if let Ok(p) = v.parse::<u16>() {
            args.port = p;
        }
    }
    if let Ok(v) = std::env::var("TRACE_STATIC_DIR") {
        args.static_dir = Some(PathBuf::from(v));
    }
    check_schema(&args.db_path);
    let fts_enabled = ensure_search_index(&args.db_path);

    // Source lookups are confined to this root: the flag if given, else the
    // trace's recorded source_root (so paths resolve even when the server runs
    // from a different directory than the traced program), else the cwd.
    let source_root = args
        .source_root
        .clone()
        .or_else(|| {
            Connection::open(&args.db_path)
                .ok()
                .and_then(|c| trace_debugger::read_meta(&c, "source_root"))
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("."));
    let source_root = source_root.canonicalize().unwrap_or(source_root);

    let state = AppState {
        db_path: Arc::new(args.db_path.clone()),
        fts_enabled,
        source_root: Arc::new(source_root.clone()),
    };

    // The UI is served same-origin (static dir, or Vite's dev proxy), so no
    // cross-origin access is needed. A wildcard here would let any page the user
    // has open read this server's responses — including source file contents.
    let cors = CorsLayer::new()
        .allow_origin([
            "http://localhost:5173".parse().unwrap(),
            "http://127.0.0.1:5173".parse().unwrap(),
        ])
        .allow_methods(Any)
        .allow_headers(Any);

    let api = Router::new()
        .route("/health", get(health))
        .route("/events", get(list_events))
        .route("/event/:id", get(get_event))
        .route("/files", get(list_files))
        .route("/source", get(get_source))
        .with_state(state.clone());

    let mut app = Router::new()
        .nest("/api", api)
        .layer(TraceLayer::new_for_http())
        .layer(cors);

    // Static serving if provided (for production)
    if let Some(dir) = args.static_dir.clone() {
        let serve = ServeDir::new(dir).append_index_html_on_directories(true);
        app = app.nest_service("/", serve);
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    println!(
        "Trace server listening on http://{addr} with db={} (search={})",
        args.db_path,
        if fts_enabled { "fts5" } else { "like" }
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
