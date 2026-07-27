use rusqlite::{Connection, params};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempDb {
    path: PathBuf,
}

impl TempDb {
    fn new(prefix: &str) -> Self {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0))
            .as_nanos();
        let name = format!("{prefix}-{}-{ts}.db", std::process::id());
        let path = env::temp_dir().join(name);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(format!("{}-wal", self.path.display()));
        let _ = fs::remove_file(format!("{}-shm", self.path.display()));
    }
}

#[derive(Debug, Clone, Copy)]
struct PerfStats {
    min: Duration,
    median: Duration,
    p95: Duration,
    max: Duration,
    avg: Duration,
}

#[derive(Debug, Clone, Copy)]
enum SearchMode {
    Like,
    Fts,
}

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_search_mode() -> SearchMode {
    match env::var("TRACE_LOAD_SEARCH_MODE")
        .unwrap_or_else(|_| "fts".to_string())
        .to_ascii_lowercase()
        .as_str()
    {
        "like" => SearchMode::Like,
        _ => SearchMode::Fts,
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn to_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn summarize(samples: &[Duration]) -> PerfStats {
    assert!(!samples.is_empty(), "perf sample set must be non-empty");

    let mut sorted = samples.to_vec();
    sorted.sort_unstable();

    let len = sorted.len();
    let median = sorted[len / 2];
    let p95 = sorted[((len - 1) * 95) / 100];
    let total_nanos: u128 = sorted.iter().map(|d| d.as_nanos()).sum();
    let avg_nanos = (total_nanos / (len as u128)).min(u64::MAX as u128) as u64;

    PerfStats {
        min: sorted[0],
        median,
        p95,
        max: sorted[len - 1],
        avg: Duration::from_nanos(avg_nanos),
    }
}

fn setup_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        CREATE TABLE IF NOT EXISTS spans (
          id INTEGER PRIMARY KEY,
          parent_id INTEGER,
          name TEXT,
          file TEXT,
          line INTEGER,
          module TEXT,
          fields_json TEXT,
          ts_start_ns INTEGER,
          ts_end_ns INTEGER
        );
        CREATE TABLE IF NOT EXISTS events (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          span_id INTEGER,
          level TEXT,
          message TEXT,
          file TEXT,
          line INTEGER,
          module TEXT,
          fields_json TEXT,
          ts_ns INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts_ns);
        CREATE INDEX IF NOT EXISTS idx_events_loc ON events(file, line);
        CREATE INDEX IF NOT EXISTS idx_spans_parent ON spans(parent_id);
        "#,
    )
}

fn ensure_search_index(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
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
    )?;
    conn.execute("INSERT INTO events_fts(events_fts) VALUES('rebuild')", [])?;
    Ok(())
}

fn seed_events(conn: &mut Connection, n: usize) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO events (span_id, level, message, file, line, module, fields_json, ts_ns)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )?;

        for i in 0..n {
            let level = match i % 5 {
                0 => "ERROR",
                1 => "WARN",
                2 => "INFO",
                3 => "DEBUG",
                _ => "TRACE",
            };
            let file = format!("src/service/module_{}.rs", i % 24);
            let line = ((i % 400) + 1) as i64;
            let message = if i % 97 == 0 {
                format!("checkout timeout order_id={} worker={}", i % 20_000, i % 32)
            } else {
                format!("work item={} phase={}", i, if i % 2 == 0 { "start" } else { "end" })
            };
            let fields = format!(
                r#"{{"order_id":{},"phase":"{}","worker":{}}}"#,
                i % 20_000,
                if i % 2 == 0 { "start" } else { "end" },
                i % 32
            );
            let ts_ns = 1_700_000_000_000_000_000_i64 + i as i64;

            stmt.execute(params![
                rusqlite::types::Null,
                level,
                message,
                file,
                line,
                "trace_debugger::load",
                fields,
                ts_ns
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn explain_details(conn: &Connection, sql: &str, p1: Option<&str>, p2: Option<i64>) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("prepare explain query plan");
    let mut out = Vec::new();

    match (p1, p2) {
        (Some(a), Some(b)) => {
            let mut rows = stmt
                .query(params![a, b])
                .expect("run explain query plan with 2 params");
            while let Some(row) = rows.next().expect("read explain row") {
                out.push(row.get::<_, String>(3).expect("read explain detail"));
            }
        }
        (Some(a), None) => {
            let mut rows = stmt
                .query(params![a])
                .expect("run explain query plan with 1 param");
            while let Some(row) = rows.next().expect("read explain row") {
                out.push(row.get::<_, String>(3).expect("read explain detail"));
            }
        }
        (None, None) => {
            let mut rows = stmt.query([]).expect("run explain query plan");
            while let Some(row) = rows.next().expect("read explain row") {
                out.push(row.get::<_, String>(3).expect("read explain detail"));
            }
        }
        (None, Some(_)) => unreachable!("unsupported parameter combination"),
    }

    out
}

#[test]
fn query_plans_use_expected_indexes() {
    let tmp = TempDb::new("trace-debugger-planner");
    let mut conn = Connection::open(tmp.path()).expect("open temp db");
    setup_schema(&conn).expect("setup schema");
    seed_events(&mut conn, 50_000).expect("seed events");
    ensure_search_index(&conn).expect("ensure search index");

    let plan_recent = explain_details(
        &conn,
        "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
         FROM events ORDER BY ts_ns LIMIT 200 OFFSET 0",
        None,
        None,
    );
    assert!(
        plan_recent.iter().any(|d| d.contains("idx_events_ts")),
        "expected idx_events_ts usage for ORDER BY ts_ns, got: {plan_recent:?}"
    );

    let plan_location = explain_details(
        &conn,
        "SELECT id FROM events WHERE file = ? AND line = ? LIMIT 1",
        Some("src/service/module_0.rs"),
        Some(1),
    );
    assert!(
        plan_location.iter().any(|d| d.contains("idx_events_loc")),
        "expected idx_events_loc usage for file+line lookup, got: {plan_location:?}"
    );

    let plan_fts = explain_details(
        &conn,
        "SELECT e.id FROM events e
         JOIN events_fts ON events_fts.rowid = e.id
         WHERE events_fts MATCH ? LIMIT 50",
        Some("module_7"),
        None,
    );
    assert!(
        plan_fts.iter().any(|d| d.contains("VIRTUAL TABLE")),
        "expected virtual table usage for FTS lookup, got: {plan_fts:?}"
    );
}

#[test]
#[ignore = "expensive load test; run manually with --ignored --nocapture"]
fn high_load_query_latency_regression() {
    let events = env_usize("TRACE_LOAD_EVENTS", 200_000);
    let iters = env_usize("TRACE_LOAD_ITERS", 40).max(1);
    let max_recent_avg_ms = env_u64("TRACE_LOAD_MAX_RECENT_AVG_MS", 1200);
    let max_search_avg_ms = env_u64("TRACE_LOAD_MAX_SEARCH_AVG_MS", 1500);
    let search_mode = env_search_mode();

    let tmp = TempDb::new("trace-debugger-load");
    let mut conn = Connection::open(tmp.path()).expect("open temp db");
    setup_schema(&conn).expect("setup schema");

    let start_seed = Instant::now();
    seed_events(&mut conn, events).expect("seed events");
    let seed_elapsed = start_seed.elapsed();
    let index_elapsed = if matches!(search_mode, SearchMode::Fts) {
        let start_index = Instant::now();
        ensure_search_index(&conn).expect("ensure search index");
        Some(start_index.elapsed())
    } else {
        None
    };
    eprintln!(
        "[load-test] mode={search_mode:?} seeded {} events in {:.2} ms ({:.0} events/s)",
        events,
        to_ms(seed_elapsed),
        (events as f64) / seed_elapsed.as_secs_f64().max(0.001)
    );
    if let Some(index_elapsed) = index_elapsed {
        eprintln!("[load-test] built search index in {:.2} ms", to_ms(index_elapsed));
    }

    let mut recent_stmt = conn
        .prepare_cached(
            "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
             FROM events ORDER BY ts_ns LIMIT 200 OFFSET ?",
        )
        .expect("prepare recent query");

    let mut search_stmt = conn
        .prepare_cached(
            match search_mode {
                SearchMode::Fts => {
                    "SELECT e.id, e.ts_ns, e.level, e.file, e.line, e.message, e.fields_json, e.span_id
                     FROM events e
                     JOIN events_fts ON events_fts.rowid = e.id
                     WHERE events_fts MATCH ?
                     ORDER BY e.ts_ns
                     LIMIT 200 OFFSET ?"
                }
                SearchMode::Like => {
                    "SELECT id, ts_ns, level, file, line, message, fields_json, span_id
                     FROM events
                     WHERE (message LIKE ? OR fields_json LIKE ? OR level LIKE ? OR file LIKE ?)
                     ORDER BY ts_ns
                     LIMIT 200 OFFSET ?"
                }
            },
        )
        .expect("prepare search query");

    let max_offset = events.saturating_sub(200).max(1);
    let mut recent_samples = Vec::with_capacity(iters);
    let mut search_samples = Vec::with_capacity(iters);

    for i in 0..iters {
        let offset = ((i * 200) % max_offset) as i64;

        let start_recent = Instant::now();
        let mut rows = recent_stmt
            .query(params![offset])
            .expect("execute recent query");
        let mut seen_recent = 0usize;
        while rows.next().expect("read recent row").is_some() {
            seen_recent += 1;
        }
        recent_samples.push(start_recent.elapsed());
        assert!(seen_recent > 0, "recent query returned no rows");

        let search = if i % 2 == 0 {
            match search_mode {
                SearchMode::Fts => "order_id 42".to_string(),
                SearchMode::Like => "%order_id=42%".to_string(),
            }
        } else {
            match search_mode {
                SearchMode::Fts => "module_7".to_string(),
                SearchMode::Like => "%module_7.rs%".to_string(),
            }
        };

        let start_search = Instant::now();
        let mut rows = match search_mode {
            SearchMode::Fts => search_stmt
                .query(params![search, 0_i64])
                .expect("execute search query"),
            SearchMode::Like => search_stmt
                .query(params![search, search, search, search, 0_i64])
                .expect("execute search query"),
        };
        let mut seen_search = 0usize;
        while rows.next().expect("read search row").is_some() {
            seen_search += 1;
        }
        search_samples.push(start_search.elapsed());
        assert!(seen_search > 0, "search query returned no rows");
    }

    let recent = summarize(&recent_samples);
    let search = summarize(&search_samples);
    eprintln!(
        "[load-test] recent-query ms: min={:.2} median={:.2} p95={:.2} max={:.2} avg={:.2}",
        to_ms(recent.min),
        to_ms(recent.median),
        to_ms(recent.p95),
        to_ms(recent.max),
        to_ms(recent.avg)
    );
    eprintln!(
        "[load-test] search-query ms: min={:.2} median={:.2} p95={:.2} max={:.2} avg={:.2}",
        to_ms(search.min),
        to_ms(search.median),
        to_ms(search.p95),
        to_ms(search.max),
        to_ms(search.avg)
    );

    assert!(
        recent.avg <= Duration::from_millis(max_recent_avg_ms),
        "recent-query avg {:.2}ms exceeded budget {}ms",
        to_ms(recent.avg),
        max_recent_avg_ms
    );
    assert!(
        search.avg <= Duration::from_millis(max_search_avg_ms),
        "search-query avg {:.2}ms exceeded budget {}ms",
        to_ms(search.avg),
        max_search_avg_ms
    );
}
