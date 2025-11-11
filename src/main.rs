

use std::{collections::{HashMap, HashSet}, error::Error, fs, io};

use chrono::{DateTime, Utc};
use crossterm::event::{self, Event as CEvent, KeyCode};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::{backend::CrosstermBackend, layout::{Constraint, Direction, Layout}, style::{Modifier, Style}, text::{Span, Line}, widgets::{Block, Borders, List, ListItem, Paragraph}, Terminal};
use rusqlite::Connection;

#[derive(Debug, Clone)]
struct Row {
    id: i64,
    ts_ns: i64,
    level: String,
    file: Option<String>,
    line: Option<i64>,
    message: String,
    fields_json: String,
    span_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Navigate,
    FilterEdit,
    Goto,
}

#[derive(Debug, Clone)]
struct SpanRow {
    id: i64,
    parent_id: Option<i64>,
    name: String,
    file: Option<String>,
    line: Option<i64>,
    ts_start_ns: i64,
    ts_end_ns: Option<i64>,
}

fn load_events(conn: &Connection, filter_sql: &str) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, ts_ns, level, file, line, message, fields_json, span_id FROM events {} ORDER BY ts_ns",
        filter_sql
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(Row {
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

fn load_spans(conn: &Connection) -> rusqlite::Result<HashMap<i64, SpanRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_id, name, file, line, ts_start_ns, ts_end_ns FROM spans",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(SpanRow {
            id: r.get(0)?,
            parent_id: r.get::<_, Option<i64>>(1)?,
            name: r.get::<_, String>(2)?,
            file: r.get::<_, Option<String>>(3)?,
            line: r.get::<_, Option<i64>>(4)?,
            ts_start_ns: r.get::<_, i64>(5)?,
            ts_end_ns: r.get::<_, Option<i64>>(6)?,
        })
    })?
    .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().map(|s| (s.id, s)).collect())
}

fn fmt_ts(ns: i64) -> String {
    let s = ns / 1_000_000_000;
    let n = ns % 1_000_000_000;
    let dt = DateTime::<Utc>::from_timestamp(s, n as u32).unwrap_or_else(|| Utc::now());
    dt.format("%H:%M:%S%.3f").to_string()
}

fn build_like_filter(term: &str) -> String {
    // naive escaping for single quotes in LIKE pattern
    let esc = term.replace('\'', "''");
    format!(
        "WHERE (message LIKE '%{q}%' OR fields_json LIKE '%{q}%' OR level LIKE '%{q}%' OR file LIKE '%{q}%')",
        q = esc
    )
}

struct SourceCache {
    // file path -> lines
    files: HashMap<String, Vec<String>>,
}

impl SourceCache {
    fn new() -> Self {
        Self { files: HashMap::new() }
    }
    fn get_or_load(&mut self, path: &str) -> &Vec<String> {
        if !self.files.contains_key(path) {
            let text = fs::read_to_string(path).unwrap_or_default();
            let lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
            self.files.insert(path.to_string(), lines);
        }
        // safe as we just inserted if missing
        self.files.get(path).unwrap()
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "trace.db".into());
    let conn = Connection::open(path)?;

    let mut filter = String::new(); // raw SQL WHERE clause suffix like: WHERE level != 'TRACE'
    let mut mode = Mode::Navigate;
    let mut input_buffer = String::new(); // used in FilterEdit and Goto
    let mut list = load_events(&conn, "")?;
    let mut spans = load_spans(&conn).unwrap_or_default();
    let mut events_by_file: HashMap<String, HashSet<i64>> = HashMap::new();
    for r in &list {
        if let (Some(f), Some(l)) = (&r.file, r.line) {
            events_by_file.entry(f.clone()).or_default().insert(l);
        }
    }
    let mut src_cache = SourceCache::new();
    let mut breakpoints: HashMap<String, HashSet<i64>> = HashMap::new();
    let mut idx: usize = 0;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    crossterm::execute!(&mut stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    loop {
        terminal.draw(|f| {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(5),
                    Constraint::Length(3),
                ])
                .split(f.area());

            let header = Paragraph::new(Line::from(vec![
                Span::styled("Trail — offline trace browser", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("  |  keys: j/k next/prev, i in, o out, b toggle bp, c continue, / filter, g goto file:line, q quit"),
            ]));
            f.render_widget(header, chunks[0]);

            // Split main area horizontally into events list (left) and source pane (right)
            let main_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
                .split(chunks[1]);

            // Left: events list
            let items: Vec<ListItem> = list.iter().enumerate().map(|(i, r)| {
                let sel = i == idx;
                let ts = fmt_ts(r.ts_ns);
                let (loc, at_bp) = match (&r.file, r.line) {
                    (Some(f), Some(l)) => {
                        let at_bp = breakpoints.get(f).map(|s| s.contains(&l)).unwrap_or(false);
                        (format!("{}:{}", f, l), at_bp)
                    }
                    (Some(f), None) => (f.clone(), false),
                    _ => ("".into(), false),
                };
                let bp_mark = if at_bp { "● " } else { "  " };
                let text = format!("{}[{:<8}] {}  {:<40}  {}", bp_mark, r.level, ts, loc, r.message);
                let mut item = ListItem::new(text);
                if sel { item = item.style(Style::default().add_modifier(Modifier::REVERSED)); }
                item
            }).collect();
            let list_w = List::new(items).block(Block::default().borders(Borders::ALL).title("events"));
            f.render_widget(list_w, main_chunks[0]);

            // Right: optional span stack (top) and source viewer (bottom)
            let right_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(3)])
                .split(main_chunks[1]);

            // Span stack view
            let span_lines: Vec<Line> = if let Some(cur) = list.get(idx) {
                if let Some(sid) = cur.span_id {
                    // Build stack up to root
                    let mut names: Vec<String> = Vec::new();
                    let mut current = Some(sid);
                    let mut guard = 0;
                    while let Some(cid) = current {
                        if let Some(sp) = spans.get(&cid) {
                            names.push(sp.name.clone());
                            current = sp.parent_id;
                        } else {
                            break;
                        }
                        guard += 1;
                        if guard > 128 { break; }
                    }
                    let chain = names.into_iter().rev().collect::<Vec<_>>().join(" → ");
                    vec![Line::from(format!("span: {}", chain))]
                } else {
                    vec![Line::from("span: <none>")]
                }
            } else {
                vec![Line::from("span: <none>")]
            };
            let span_w = Paragraph::new(span_lines).block(Block::default().borders(Borders::ALL).title("span"));
            f.render_widget(span_w, right_chunks[0]);

            // Source view
            let mut src_lines: Vec<Line> = Vec::new();
            let mut scroll_y: u16 = 0;
            if let Some(cur) = list.get(idx) {
                if let (Some(f), Some(lno)) = (&cur.file, cur.line) {
                    let file_lines = src_cache.get_or_load(f);
                    let marks = events_by_file.get(f);
                    let bp_set = breakpoints.get(f);
                    // Compute scroll to center current line if possible
                    let total_lines = file_lines.len() as i64;
                    let mut cur_line = lno - 1;
                    if cur_line < 0 { cur_line = 0; }
                    let view_h = right_chunks[1].height.saturating_sub(2) as i64; // minus borders
                    let half = (view_h / 2).max(0);
                    let mut start = cur_line - half;
                    if start < 0 { start = 0; }
                    if start > total_lines - view_h { start = (total_lines - view_h).max(0); }
                    scroll_y = start as u16;
                    for (idx0, line_text) in file_lines.iter().enumerate() {
                        let ln = (idx0 as i64) + 1;
                        let is_cur = ln == lno;
                        let has_event = marks.map(|s| s.contains(&ln)).unwrap_or(false);
                        let has_bp = bp_set.map(|s| s.contains(&ln)).unwrap_or(false);
                        let mark = if is_cur { "▶" } else if has_bp { "●" } else if has_event { "•" } else { " " };
                        let rendered = format!("{:>5} {} {}", ln, mark, line_text);
                        let mut line = Line::from(rendered);
                        if is_cur {
                            line = line.style(Style::default().add_modifier(Modifier::REVERSED));
                        }
                        src_lines.push(line);
                    }
                } else {
                    src_lines.push(Line::from("no source location for current event"));
                }
            } else {
                src_lines.push(Line::from("no events"));
            }
            let mut src_w = Paragraph::new(src_lines).block(Block::default().borders(Borders::ALL).title("source"));
            src_w = src_w.scroll((scroll_y, 0));
            f.render_widget(src_w, right_chunks[1]);

            let footer_text = match mode {
                Mode::Navigate => filter.clone(),
                Mode::FilterEdit => format!("FILTER: {}", input_buffer),
                Mode::Goto => format!("GOTO file:line → {}", input_buffer),
            };
            let filter_w = Paragraph::new(footer_text).block(Block::default().borders(Borders::ALL).title("filter / prompt"));
            f.render_widget(filter_w, chunks[2]);
        })?;

        if event::poll(std::time::Duration::from_millis(250))? {
            match event::read()? {
                CEvent::Key(k) => match k.code {
                    KeyCode::Char('q') if mode == Mode::Navigate => break,
                    KeyCode::Char('j') | KeyCode::Down if mode == Mode::Navigate => { if idx + 1 < list.len() { idx += 1; } },
                    KeyCode::Char('k') | KeyCode::Up if mode == Mode::Navigate => { if idx > 0 { idx -= 1; } },
                    KeyCode::Char('b') if mode == Mode::Navigate => {
                        if let Some(cur) = list.get(idx) {
                            if let (Some(f), Some(l)) = (&cur.file, cur.line) {
                                let set = breakpoints.entry(f.clone()).or_default();
                                if set.contains(&l) {
                                    set.remove(&l);
                                } else {
                                    set.insert(l);
                                }
                            }
                        }
                    }
                    KeyCode::Char('c') if mode == Mode::Navigate => {
                        // continue to next breakpoint
                        if !breakpoints.is_empty() {
                            if let Some((j, _)) = list.iter().enumerate().skip(idx + 1).find(|(_, r)| {
                                if let (Some(f), Some(l)) = (&r.file, r.line) {
                                    breakpoints.get(f).map(|s| s.contains(&l)).unwrap_or(false)
                                } else { false }
                            }) {
                                idx = j;
                            }
                        }
                    }
                    KeyCode::Char('/') if mode == Mode::Navigate => {
                        mode = Mode::FilterEdit;
                        input_buffer = String::new();
                    }
                    KeyCode::Enter if mode == Mode::FilterEdit => {
                        // Apply filter: if starts with WHERE (case-insensitive), use as-is; else treat as simple search term
                        let f = if input_buffer.trim().to_uppercase().starts_with("WHERE") {
                            input_buffer.clone()
                        } else if input_buffer.trim().is_empty() {
                            String::new()
                        } else {
                            build_like_filter(&input_buffer)
                        };
                        filter = f;
                        list = load_events(&conn, &filter)?; idx = 0;
                        // rebuild events_by_file for markers
                        events_by_file.clear();
                        for r in &list {
                            if let (Some(f), Some(l)) = (&r.file, r.line) {
                                events_by_file.entry(f.clone()).or_default().insert(l);
                            }
                        }
                        mode = Mode::Navigate;
                    }
                    KeyCode::Esc if mode == Mode::FilterEdit => { mode = Mode::Navigate; }
                    KeyCode::Backspace if mode == Mode::FilterEdit => { input_buffer.pop(); }
                    KeyCode::Char(c) if mode == Mode::FilterEdit => { input_buffer.push(c); }
                    KeyCode::Char('g') if mode == Mode::Navigate => {
                        mode = Mode::Goto;
                        input_buffer.clear();
                    }
                    KeyCode::Enter if mode == Mode::Goto => {
                        // parse "file:line"
                        if let Some((fpart, lpart)) = input_buffer.rsplit_once(':') {
                            if let Ok(line_no) = lpart.trim().parse::<i64>() {
                                if let Some((j, _)) = list.iter().enumerate().skip(idx + 1).find(|(_, r)| {
                                    r.file.as_deref() == Some(fpart) && r.line == Some(line_no)
                                }) {
                                    idx = j;
                                }
                            }
                        }
                        mode = Mode::Navigate;
                    }
                    KeyCode::Esc if mode == Mode::Goto => { mode = Mode::Navigate; }
                    KeyCode::Backspace if mode == Mode::Goto => { input_buffer.pop(); }
                    KeyCode::Char(c) if mode == Mode::Goto => { input_buffer.push(c); }
                    KeyCode::Char('i') if mode == Mode::Navigate => {
                        // "in": move to first event with same span_id (child scope) after idx
                        if let Some(cur) = list.get(idx) {
                            let cur_ts = cur.ts_ns;
                            if let Some(sid) = cur.span_id {
                                // find the next event in same span with ts > cur_ts
                                if let Some((j, _)) = list.iter().enumerate().skip(idx + 1).find(|(_, r)| r.span_id == Some(sid) && r.ts_ns > cur_ts) { idx = j; }
                            }
                        }
                    }
                    KeyCode::Char('o') if mode == Mode::Navigate => {
                        // "out": if we know the current span end timestamp, jump to first event after it; else fallback to different span_id
                        if let Some(cur) = list.get(idx) {
                            if let Some(sid) = cur.span_id {
                                if let Some(sp) = spans.get(&sid) {
                                    if let Some(end_ns) = sp.ts_end_ns {
                                        if let Some((j, _)) = list.iter().enumerate().skip(idx + 1).find(|(_, r)| r.ts_ns > end_ns) { idx = j; }
                                    } else {
                                        // no end timestamp recorded; fallback
                                        let cur_sid = cur.span_id;
                                        if let Some((j, _)) = list.iter().enumerate().skip(idx + 1).find(|(_, r)| r.span_id != cur_sid) { idx = j; }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    disable_raw_mode()?;
    let mut stdout2 = io::stdout();
    crossterm::execute!(&mut stdout2, LeaveAlternateScreen)?;
    Ok(())
}
