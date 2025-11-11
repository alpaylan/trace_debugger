import React, { useEffect, useMemo, useRef, useState } from 'react';
import { EventDetail, EventRow, fetchSource } from './api';
import { loadDatabase, all, get } from './db';

function fmtTs(ns: number) {
  const s = Math.floor(ns / 1_000_000_000);
  const ms = Math.floor((ns % 1_000_000_000) / 1_000_000);
  const d = new Date(s * 1000);
  return `${d.toLocaleTimeString()} .${ms.toString().padStart(3, '0')}`;
}

function inlineFields(fields_json?: string | null) {
  if (!fields_json) return '';
  try {
    const obj = JSON.parse(fields_json) as Record<string, unknown>;
    const parts: string[] = [];
    for (const [k, v] of Object.entries(obj)) {
      if (k === 'message') continue;
      let val = typeof v === 'string' ? v : JSON.stringify(v);
      // Strip surrounding quotes for short scalars
      if (val.length <= 40) val = String(val).replace(/^"(.*)"$/, '$1');
      parts.push(`${k}=${val}`);
    }
    return parts.join(' ');
  } catch {
    return '';
  }
}

export default function App() {
  const [q, setQ] = useState('');
  const [events, setEvents] = useState<EventRow[]>([]);
  const [dbReady, setDbReady] = useState(false);
  const [dbStatus, setDbStatus] = useState<string>('Loading database…');
  const [loading, setLoading] = useState(false);
  const [selected, setSelected] = useState<EventRow | null>(null);
  const [selectedIdx, setSelectedIdx] = useState<number | null>(null);
  const [detail, setDetail] = useState<EventDetail | null>(null);
  const [source, setSource] = useState<{ path: string; lines: string[] } | null>(null);
  const [sourceError, setSourceError] = useState<string | null>(null);
  const [leftPct, setLeftPct] = useState(50);
  const draggingRef = useRef(false);
  const [breakpoints, setBreakpoints] = useState<Record<string, Set<number>>>({});

  // Resizer handlers
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      if (!draggingRef.current) return;
      const w = (document.getElementById('root') as HTMLElement).clientWidth;
      const pct = Math.min(80, Math.max(20, (e.clientX / w) * 100));
      setLeftPct(pct);
    };
    const onUp = () => { draggingRef.current = false; };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
    return () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setDbStatus('Loading database…');
    loadDatabase()
      .then((db) => {
        if (cancelled) return;
        setDbReady(true);
        setDbStatus('Querying events…');
        const rows = all<any>(db, "SELECT id, ts_ns, level, file, line, message, fields_json, span_id FROM events ORDER BY ts_ns");
        const mapped: EventRow[] = rows.map((r) => ({
          id: r.id,
          ts_ns: r.ts_ns,
          level: r.level,
          file: r.file ?? null,
          line: r.line ?? null,
          message: r.message,
          fields_json: r.fields_json ?? null,
          span_id: r.span_id ?? null,
        }));
        setEvents(mapped);
        setDbStatus(`Loaded ${mapped.length} events`);
        if (!selected && mapped.length > 0) {
          setSelectedIdx(0);
          setSelected(mapped[0]);
        }
      })
      .catch((e) => {
        console.error('db load error', e);
        setDbStatus(`Database error: ${String(e)}`);
      })
      .finally(() => setLoading(false));
    return () => { cancelled = true; };
  }, []);

  useEffect(() => {
    if (!selected) return;
    loadDatabase()
      .then((db) => {
        const row = get<any>(db, "SELECT id, ts_ns, level, file, line, message, fields_json, span_id FROM events WHERE id = ?", [selected.id]);
        if (!row) {
          setDetail(null);
          setSource(null);
          setSourceError('Event detail missing');
          return;
        }
        const normalized = { row, fields: row.fields_json ? JSON.parse(row.fields_json) : null } as any;
        setDetail(normalized);
        const f = row.file ?? null;
        if (f) {
          fetchSource(f)
            .then((s) => { setSource(s); setSourceError(null); })
            .catch((e) => { setSource(null); setSourceError(String(e)); });
        } else {
          setSource(null);
          setSourceError('Event has no source location');
        }
      })
      .catch((e) => { setDetail(null); setSource(null); setSourceError(String(e)); });
  }, [selected?.id]);

  const filtered = useMemo(() => {
    const term = q.trim().toLowerCase();
    if (!term) return events;
    return events.filter((ev) => {
      const loc = ev.file ? `${ev.file}${ev.line ? `:${ev.line}` : ''}` : '';
      const fieldsText = ev.fields_json || '';
      return (
        ev.message.toLowerCase().includes(term) ||
        (ev.level || '').toLowerCase().includes(term) ||
        loc.toLowerCase().includes(term) ||
        fieldsText.toLowerCase().includes(term)
      );
    });
  }, [q, events]);

  function selectByIndex(idx: number) {
    if (idx < 0 || idx >= events.length) return;
    setSelectedIdx(idx);
    setSelected(events[idx]);
  }

  function stepPrev() {
    if (selectedIdx == null) return;
    const nextIdx = selectedIdx - 1;
    if (nextIdx >= 0) selectByIndex(nextIdx);
  }
  function stepNext() {
    if (selectedIdx == null) return;
    const nextIdx = selectedIdx + 1;
    if (nextIdx < events.length) selectByIndex(nextIdx);
  }
  function continueToNextBreakpoint() {
    if (selectedIdx == null) return;
    for (let i = selectedIdx + 1; i < events.length; i++) {
      const ev = events[i];
      if (ev.file && ev.line != null) {
        const set = breakpoints[ev.file];
        if (set && set.has(ev.line)) {
          selectByIndex(i);
          return;
        }
      }
    }
  }
  function toggleBreakpoint(path: string, line: number) {
    setBreakpoints((prev) => {
      const next = { ...prev };
      const set = new Set<number>(prev[path] ? Array.from(prev[path]!) : []);
      if (set.has(line)) set.delete(line); else set.add(line);
      next[path] = set;
      return next;
    });
  }

  return (
    <div style={{ display: 'flex', height: '100%', width: '100%' }}>
      {/* Left: Debug pane (code + controls) */}
      <div style={{ width: `${leftPct}%`, borderRight: '1px solid #ddd', display: 'flex', flexDirection: 'column', minWidth: 200 }}>
        <div style={{ padding: 8, borderBottom: '1px solid #eee', display: 'flex', alignItems: 'center', gap: 8 }}>
          <strong>Debug</strong>
          <div style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            <button onClick={stepPrev} disabled={selectedIdx == null || selectedIdx <= 0}>Step ◀</button>
            <button onClick={stepNext} disabled={selectedIdx == null || (selectedIdx + 1) >= events.length}>Step ▶</button>
            <button onClick={continueToNextBreakpoint} disabled={selectedIdx == null}>Continue</button>
          </div>
        </div>
        <div style={{ padding: 8, borderBottom: '1px solid #f3f3f3', color: '#666', fontSize: 12 }}>
          {source?.path ?? 'No source'}
        </div>
        <div style={{ flex: 1, overflow: 'auto', fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace', fontSize: 13, padding: '6px 8px' }}>
          {sourceError ? (
            <div style={{ color: '#c00' }}>{sourceError}</div>
          ) : source?.lines?.length ? (
            source.lines.map((line, idx) => {
              const ln = idx + 1;
              const isCurrent = detail?.row.line != null && ln === detail?.row.line;
              const filePath = source?.path!;
              const set = breakpoints[filePath];
              const hasBp = set && set.has(ln);
              return (
                <div key={idx} style={{ background: isCurrent ? '#fff7e6' : undefined, display: 'flex' }}>
                  <span
                    onClick={() => toggleBreakpoint(filePath, ln)}
                    title="Toggle breakpoint"
                    style={{
                      width: 24, userSelect: 'none', cursor: 'pointer',
                      color: hasBp ? '#d00' : '#999', textAlign: 'right', paddingRight: 4
                    }}
                  >
                    {hasBp ? '●' : '·'}
                  </span>
                  <span style={{ color: '#999', width: 48, display: 'inline-block', userSelect: 'none' }}>{String(ln).padStart(4, ' ')}</span>{' '}
                  <span>{line}</span>
                </div>
              );
            })
          ) : (
            <div style={{ color: '#777' }}>No source</div>
          )}
        </div>
      </div>
      {/* Resizer */}
      <div
        onMouseDown={() => { draggingRef.current = true; }}
        style={{ width: 6, cursor: 'col-resize', background: 'transparent' }}
        title="Drag to resize"
      />
      {/* Right: Logs pane */}
      <div style={{ flex: 1, display: 'grid', gridTemplateRows: 'auto 1fr 45%', height: '100%' }}>
        <div style={{ padding: 8, borderBottom: '1px solid #eee', display: 'flex', gap: 8, alignItems: 'center' }}>
          <strong>Logs</strong>
          <span style={{ color: '#888', fontSize: 12 }}>{dbStatus}</span>
          <input
            value={q}
            onChange={(e) => {
              setQ(e.target.value);
            }}
            placeholder="Search (message, fields, level, file)"
            style={{ width: '100%', padding: 6, marginLeft: 8 }}
          />
        </div>
        <div style={{ overflow: 'auto', borderBottom: '1px solid #ddd' }}>
          <table style={{ width: '100%', borderCollapse: 'collapse' }}>
            <thead>
              <tr style={{ position: 'sticky', top: 0, background: '#fafafa' }}>
                <th style={{ textAlign: 'left', padding: 6, borderBottom: '1px solid #eee' }}>Level</th>
                <th style={{ textAlign: 'left', padding: 6, borderBottom: '1px solid #eee' }}>Time</th>
                <th style={{ textAlign: 'left', padding: 6, borderBottom: '1px solid #eee' }}>Location</th>
                <th style={{ textAlign: 'left', padding: 6, borderBottom: '1px solid #eee' }}>Message</th>
                <th style={{ textAlign: 'left', padding: 6, borderBottom: '1px solid #eee' }}>Fields</th>
              </tr>
            </thead>
            <tbody>
              {loading ? (
                <tr><td colSpan={4} style={{ padding: 8 }}>Loading…</td></tr>
              ) : filtered.length === 0 ? (
                <tr><td colSpan={4} style={{ padding: 8 }}>No events</td></tr>
              ) : (
                filtered.map((ev, i) => {
                  const loc = ev.file ? `${ev.file}${ev.line ? `:${ev.line}` : ''}` : '';
                  const sel = selected?.id === ev.id;
                  return (
                    <tr
                      key={ev.id}
                      onClick={() => { setSelectedIdx(i); setSelected(ev); }}
                      style={{ background: sel ? '#eef6ff' : undefined, cursor: 'pointer' }}
                    >
                      <td style={{ padding: 6, borderBottom: '1px solid #f0f0f0' }}>[{ev.level}]</td>
                      <td style={{ padding: 6, borderBottom: '1px solid #f0f0f0' }}>{fmtTs(ev.ts_ns)}</td>
                      <td style={{ padding: 6, borderBottom: '1px solid #f0f0f0' }}>{loc}</td>
                      <td style={{ padding: 6, borderBottom: '1px solid #f0f0f0' }}>{ev.message}</td>
                      <td style={{ padding: 6, borderBottom: '1px solid #f0f0f0', color: '#555' }}>
                        <span style={{ whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis', display: 'inline-block', maxWidth: 600 }}>
                          {inlineFields(ev.fields_json)}
                        </span>
                      </td>
                    </tr>
                  );
                })
              )}
            </tbody>
          </table>
        </div>
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', minHeight: 0 }}>
          <div style={{ borderRight: '1px solid #ddd', overflow: 'auto' }}>
            <div style={{ padding: 8, borderBottom: '1px solid #eee', background: '#fafafa', position: 'sticky', top: 0 }}>
              <strong>Event</strong>
            </div>
            <div style={{ padding: 8 }}>
              {detail ? (
                <div>
                  <div><strong>id:</strong> {detail.row.id}</div>
                  <div><strong>level:</strong> {detail.row.level}</div>
                  <div><strong>timestamp:</strong> {fmtTs(detail.row.ts_ns)}</div>
                  <div><strong>span_id:</strong> {detail.row.span_id ?? ''}</div>
                  <div style={{ marginTop: 8 }}><strong>fields</strong></div>
                  <pre style={{ whiteSpace: 'pre-wrap', background: '#f7f7f7', padding: 8, border: '1px solid #eee' }}>
                    {JSON.stringify(detail.fields ?? {}, null, 2)}
                  </pre>
                </div>
              ) : (
                <div style={{ color: '#777' }}>Select an event to see details</div>
              )}
            </div>
          </div>
          <div style={{ overflow: 'auto' }}>
            <div style={{ padding: 8, borderBottom: '1px solid #eee', background: '#fafafa', position: 'sticky', top: 0 }}>
              <strong>Source</strong> {source?.path ?? ''}
            </div>
            <div style={{ fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace', fontSize: 13, padding: '6px 8px' }}>
              {source?.lines?.length ? (
                source.lines.map((line, idx) => {
                  const ln = idx + 1;
                  const isCurrent = detail?.row.line != null && ln === detail?.row.line;
                  return (
                    <div key={idx} style={{ background: isCurrent ? '#fff7e6' : undefined }}>
                      <span style={{ color: '#999', width: 48, display: 'inline-block', userSelect: 'none' }}>{String(ln).padStart(4, ' ')}</span>{' '}
                      <span>{line}</span>
                    </div>
                  );
                })
              ) : (
                <div style={{ color: '#777' }}>No source</div>
              )}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}


