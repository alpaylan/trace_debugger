import React, { useCallback, useEffect, useRef, useState } from 'react';
import { EventDetail, EventRow, fetchEvent, fetchEvents, fetchSource } from './api';

const PAGE = 500;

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
  const [items, setItems] = useState<EventRow[]>([]);
  const [hasMore, setHasMore] = useState(false);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [status, setStatus] = useState('Loading events…');
  const [selectedIdx, setSelectedIdx] = useState<number | null>(null);
  const [selected, setSelected] = useState<EventRow | null>(null);
  const [detail, setDetail] = useState<EventDetail | null>(null);
  const [source, setSource] = useState<{ path: string; lines: string[] } | null>(null);
  const [sourceError, setSourceError] = useState<string | null>(null);
  const [leftPct, setLeftPct] = useState(50);
  const draggingRef = useRef(false);
  const [breakpoints, setBreakpoints] = useState<Record<string, Set<number>>>({});

  // Guards against out-of-order responses when the query changes quickly.
  const reqSeq = useRef(0);
  const queryTimer = useRef<number | null>(null);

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

  // Commit a freshly loaded/extended list plus a selection in one shot, so
  // paging + selection can't race against React's async state batching.
  const commit = useCallback((list: EventRow[], more: boolean, idx: number | null) => {
    setItems(list);
    setHasMore(more);
    if (idx != null && idx >= 0 && idx < list.length) {
      setSelectedIdx(idx);
      setSelected(list[idx]);
    } else {
      setSelectedIdx(null);
      setSelected(null);
    }
  }, []);

  // Run a (debounced) query. Server does the FTS/LIKE search + pagination.
  const runQuery = useCallback(async (query: string) => {
    const seq = ++reqSeq.current;
    setLoading(true);
    setStatus('Searching…');
    try {
      const res = await fetchEvents({ q: query || undefined, offset: 0, limit: PAGE });
      if (seq !== reqSeq.current) return; // superseded
      const more = res.items.length === PAGE;
      commit(res.items, more, res.items.length > 0 ? 0 : null);
      setStatus(`${res.items.length}${more ? '+' : ''} events`);
    } catch (e) {
      if (seq !== reqSeq.current) return;
      commit([], false, null);
      setStatus(`Error: ${String(e)}`);
    } finally {
      if (seq === reqSeq.current) setLoading(false);
    }
  }, [commit]);

  // Debounced search on query change (also runs once on mount for q="").
  useEffect(() => {
    if (queryTimer.current) window.clearTimeout(queryTimer.current);
    queryTimer.current = window.setTimeout(() => { void runQuery(q.trim()); }, 200);
    return () => { if (queryTimer.current) window.clearTimeout(queryTimer.current); };
  }, [q, runQuery]);

  // Fetch the next page and append it, preserving the current selection.
  const loadMore = useCallback(async () => {
    if (loadingMore || !hasMore) return;
    const seq = reqSeq.current;
    setLoadingMore(true);
    try {
      const res = await fetchEvents({ q: q.trim() || undefined, offset: items.length, limit: PAGE });
      if (seq !== reqSeq.current) return; // a new query superseded this page
      setItems((prev) => prev.concat(res.items));
      setHasMore(res.items.length === PAGE);
    } finally {
      setLoadingMore(false);
    }
  }, [loadingMore, hasMore, q, items.length]);

  // Load detail + source whenever the selected event changes.
  useEffect(() => {
    if (!selected) { setDetail(null); setSource(null); setSourceError(null); return; }
    let cancelled = false;
    fetchEvent(selected.id)
      .then((d) => {
        if (cancelled) return;
        setDetail(d);
        const f = d.file ?? null;
        if (f) {
          fetchSource(f)
            .then((s) => { if (!cancelled) { setSource(s); setSourceError(null); } })
            .catch((e) => { if (!cancelled) { setSource(null); setSourceError(String(e)); } });
        } else {
          setSource(null);
          setSourceError('Event has no source location');
        }
      })
      .catch((e) => { if (!cancelled) { setDetail(null); setSource(null); setSourceError(String(e)); } });
    return () => { cancelled = true; };
  }, [selected?.id]);

  const selectByIndex = useCallback((idx: number) => {
    if (idx < 0 || idx >= items.length) return;
    setSelectedIdx(idx);
    setSelected(items[idx]);
  }, [items]);

  function stepPrev() {
    if (selectedIdx == null) return;
    if (selectedIdx - 1 >= 0) selectByIndex(selectedIdx - 1);
  }
  async function stepNext() {
    if (selectedIdx == null) return;
    const next = selectedIdx + 1;
    if (next < items.length) { selectByIndex(next); return; }
    if (!hasMore) return;
    // Past the loaded page: fetch the next one and select from *that* list.
    // (Using selectByIndex here would read the pre-fetch `items` and leave
    // `selected` behind, so the detail panes and highlight wouldn't move.)
    const res = await fetchEvents({ q: q.trim() || undefined, offset: items.length, limit: PAGE });
    const list = items.concat(res.items);
    commit(list, res.items.length === PAGE, next);
  }

  const breakpointCount = Object.values(breakpoints).reduce((n, s) => n + s.size, 0);

  // Continue forward to the next breakpoint, paging through the server as needed.
  async function continueToNextBreakpoint() {
    if (selectedIdx == null || breakpointCount === 0) return;
    let list = items;
    let more = hasMore;
    let i = selectedIdx + 1;
    setStatus('Running…');
    // Bound the scan so a Continue that never hits can't page a whole trace.
    const cap = selectedIdx + 200_000;
    while (i < cap) {
      for (; i < list.length; i++) {
        const ev = list[i];
        if (ev.file && ev.line != null && breakpoints[ev.file]?.has(ev.line)) {
          commit(list, more, i);
          setStatus(`Stopped at ${ev.file}:${ev.line}`);
          return;
        }
      }
      if (!more) break;
      const res = await fetchEvents({ q: q.trim() || undefined, offset: list.length, limit: PAGE });
      list = list.concat(res.items);
      more = res.items.length === PAGE;
    }
    // No hit: say so rather than appearing to do nothing, and keep what we loaded.
    setItems(list);
    setHasMore(more);
    setStatus(more ? `No breakpoint hit in ${list.length} events` : 'No breakpoint hit');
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
            <button onClick={stepNext} disabled={selectedIdx == null || ((selectedIdx + 1) >= items.length && !hasMore)}>Step ▶</button>
            <button
              onClick={continueToNextBreakpoint}
              disabled={selectedIdx == null || breakpointCount === 0}
              title={breakpointCount === 0 ? 'Set a breakpoint in the gutter first' : 'Continue to next breakpoint'}
            >Continue</button>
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
              const isCurrent = detail?.line != null && ln === detail?.line;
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
      <div style={{ flex: 1, display: 'grid', gridTemplateRows: 'auto 1fr 45%', height: '100%', minWidth: 0 }}>
        <div style={{ padding: 8, borderBottom: '1px solid #eee', display: 'flex', gap: 8, alignItems: 'center' }}>
          <strong>Logs</strong>
          <span style={{ color: '#888', fontSize: 12, whiteSpace: 'nowrap' }}>{loading ? 'Loading…' : status}</span>
          <input
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder="Search (message, fields, level, file)"
            style={{ width: '100%', padding: 6, marginLeft: 8 }}
          />
        </div>
        <div style={{ overflow: 'hidden', borderBottom: '1px solid #ddd', display: 'flex', flexDirection: 'column', minHeight: 0 }}>
          <div style={{ display: 'grid', gridTemplateColumns: '100px 140px 1fr 2fr 2fr', padding: '6px 8px', borderBottom: '1px solid #eee', background: '#fafafa', fontWeight: 600 }}>
            <div>Level</div>
            <div>Time</div>
            <div>Location</div>
            <div>Message</div>
            <div>Fields</div>
          </div>
          <WindowedEventList
            items={items}
            hasMore={hasMore}
            selectedId={selected?.id ?? null}
            onSelect={selectByIndex}
            onNearEnd={loadMore}
          />
        </div>
        <div style={{ overflow: 'auto', minHeight: 0 }}>
          <div style={{ padding: 8, borderBottom: '1px solid #eee', background: '#fafafa', position: 'sticky', top: 0 }}>
            <strong>Event</strong> {detail ? <span style={{ color: '#888', fontSize: 12 }}>{detail.file ?? ''}{detail.line ? `:${detail.line}` : ''}</span> : null}
          </div>
          <div style={{ padding: 8 }}>
            {detail ? (
              <div>
                <div><strong>id:</strong> {detail.id}</div>
                <div><strong>level:</strong> {detail.level}</div>
                <div><strong>timestamp:</strong> {fmtTs(detail.ts_ns)}</div>
                <div><strong>span_id:</strong> {detail.span_id ?? ''}</div>
                <div><strong>message:</strong> {detail.message}</div>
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
      </div>
    </div>
  );
}

function WindowedEventList(props: {
  items: EventRow[];
  hasMore: boolean;
  selectedId: number | null;
  onSelect: (index: number) => void;
  onNearEnd: () => void;
}) {
  const { items, hasMore, selectedId, onSelect, onNearEnd } = props;
  const rowHeight = 34;
  const overscan = 10;
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(320);

  useEffect(() => {
    const node = viewportRef.current;
    if (!node) return;
    const measure = () => setViewportHeight(node.clientHeight || 320);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(node);
    return () => ro.disconnect();
  }, []);

  const totalHeight = items.length * rowHeight;
  const start = Math.max(0, Math.floor(scrollTop / rowHeight) - overscan);
  const end = Math.min(items.length, Math.ceil((scrollTop + viewportHeight) / rowHeight) + overscan);
  const visible = items.slice(start, end);

  // Prefetch the next page as the window approaches the loaded tail.
  useEffect(() => {
    if (hasMore && end >= items.length - overscan) onNearEnd();
  }, [end, items.length, hasMore, onNearEnd]);

  return (
    <div
      ref={viewportRef}
      style={{ flex: 1, overflow: 'auto' }}
      onScroll={(e) => setScrollTop((e.currentTarget as HTMLDivElement).scrollTop)}
    >
      <div style={{ position: 'relative', height: `${totalHeight}px` }}>
        {visible.map((ev, localIndex) => {
          const index = start + localIndex;
          const loc = ev.file ? `${ev.file}${ev.line ? `:${ev.line}` : ''}` : '';
          const sel = selectedId === ev.id;
          return (
            <div
              key={ev.id}
              style={{
                position: 'absolute',
                top: `${index * rowHeight}px`,
                left: 0,
                right: 0,
                height: `${rowHeight}px`,
                display: 'grid',
                gridTemplateColumns: '100px 140px 1fr 2fr 2fr',
                padding: '6px 8px',
                boxSizing: 'border-box',
                background: sel ? '#eef6ff' : undefined,
                cursor: 'pointer',
                borderBottom: '1px solid #f6f6f6'
              }}
              onClick={() => onSelect(index)}
            >
              <div>[{ev.level}]</div>
              <div>{fmtTs(ev.ts_ns)}</div>
              <div style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{loc}</div>
              <div style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{ev.message}</div>
              <div style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', color: '#555' }}>
                {inlineFields(ev.fields_json)}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
