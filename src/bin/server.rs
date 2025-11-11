use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get},
    Json, Router,
};
use clap::Parser;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tower_http::{cors::{Any, CorsLayer}, services::ServeDir, trace::TraceLayer};
use tower::make::Shared;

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
}

#[derive(Clone)]
struct AppState {
    db_path: Arc<String>,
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

fn build_like_filter(term: &str) -> String {
    // naive escaping for single quotes in LIKE pattern
    let esc = term.replace('\'', "''");
    format!(
        "WHERE (message LIKE '%{q}%' OR fields_json LIKE '%{q}%' OR level LIKE '%{q}%' OR file LIKE '%{q}%')",
        q = esc
    )
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn list_events(
    State(state): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> Result<Json<EventsResponse>, (StatusCode, String)> {
    let conn = open_conn(&state).map_err(intern_err)?;
    let mut sql = String::from(
        "SELECT id, ts_ns, level, file, line, message, fields_json, span_id FROM events",
    );
    if let Some(term) = q.q.as_deref().filter(|s| !s.trim().is_empty()) {
        sql.push(' ');
        sql.push_str(&build_like_filter(term));
    }
    sql.push_str(" ORDER BY ts_ns");
    let limit = q.limit.unwrap_or(200).min(2000);
    let offset = q.offset.unwrap_or(0);
    sql.push_str(&format!(" LIMIT {} OFFSET {}", limit, offset));
    let mut stmt = conn.prepare(&sql).map_err(intern_err)?;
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
        })
        .map_err(intern_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(intern_err)?;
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

async fn list_files(State(state): State<AppState>) -> Result<Json<FilesResponse>, (StatusCode, String)> {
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

async fn list_events_all(
    State(state): State<AppState>,
) -> Result<Json<EventsResponse>, (StatusCode, String)> {
    let conn = open_conn(&state).map_err(intern_err)?;
    let mut stmt = conn
        .prepare("SELECT id, ts_ns, level, file, line, message, fields_json, span_id FROM events ORDER BY ts_ns")
        .map_err(intern_err)?;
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
        })
        .map_err(intern_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(intern_err)?;
    Ok(Json(EventsResponse { items: rows }))
}

#[derive(Debug, Deserialize)]
struct SourceQuery {
    path: String,
}

async fn get_source(
    Query(q): Query<SourceQuery>,
) -> Result<Json<SourceResponse>, (StatusCode, String)> {
    let content = std::fs::read_to_string(&q.path)
        .map_err(|e| (StatusCode::NOT_FOUND, format!("read source error: {e}")))?;
    let lines = content.lines().map(|s| s.to_string()).collect::<Vec<_>>();
    Ok(Json(SourceResponse { path: q.path, lines }))
}

fn intern_err<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}"))
}

async fn get_db(State(state): State<AppState>) -> Result<Response, (StatusCode, String)> {
    let bytes = std::fs::read(state.db_path.as_str())
        .map_err(|e| (StatusCode::NOT_FOUND, format!("read db error: {e}")))?;
    let mut resp = Response::new(bytes.into());
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/octet-stream"),
    );
    Ok(resp)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Args::parse();
    if let Ok(v) = std::env::var("TRACE_DB_PATH") { args.db_path = v; }
    if let Ok(v) = std::env::var("TRACE_HTTP_PORT") { if let Ok(p) = v.parse::<u16>() { args.port = p; } }
    if let Ok(v) = std::env::var("TRACE_STATIC_DIR") { args.static_dir = Some(PathBuf::from(v)); }
    let state = AppState { db_path: Arc::new(args.db_path.clone()) };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let api = Router::new()
        .route("/health", get(health))
        .route("/events", get(list_events))
        .route("/events_all", get(list_events_all))
        .route("/event/:id", get(get_event))
        .route("/files", get(list_files))
        .route("/source", get(get_source))
        .route("/db", get(get_db))
        .with_state(state.clone());

    let mut app = Router::new()
        .nest("/api", api)
        .layer(TraceLayer::new_for_http())
        .layer(cors);

    // Expose DB at root as well to simplify dev/prod fetching
    app = app.route("/db", get(get_db));

    // Static serving if provided (for production)
    if let Some(dir) = args.static_dir.clone() {
        let serve = ServeDir::new(dir).append_index_html_on_directories(true);
        app = app.nest_service("/", serve);
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    println!("Trace server listening on http://{addr} with db={}", args.db_path);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, Shared::new(app)).await?;
    Ok(())
}

