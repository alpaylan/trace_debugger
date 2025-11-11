export type EventRow = {
  id: number;
  ts_ns: number;
  level: string;
  file?: string | null;
  line?: number | null;
  message: string;
  fields_json?: string;
  span_id?: number | null;
};

export type EventDetail = {
  row: EventRow;
  fields: Record<string, unknown> | null;
};

export async function fetchEvents(params: { q?: string; offset?: number; limit?: number }) {
  const usp = new URLSearchParams();
  if (params.q) usp.set('q', params.q);
  if (params.offset != null) usp.set('offset', String(params.offset));
  if (params.limit != null) usp.set('limit', String(params.limit));
  const res = await fetch(`/api/events?${usp.toString()}`);
  if (!res.ok) throw new Error(`events error: ${res.status}`);
  return (await res.json()) as { items: EventRow[] };
}

export async function fetchEvent(id: number) {
  const res = await fetch(`/api/event/${id}`);
  if (!res.ok) throw new Error(`event error: ${res.status}`);
  return (await res.json()) as EventDetail;
}

export async function fetchAllEvents() {
  const res = await fetch(`/api/events_all`);
  if (!res.ok) throw new Error(`events_all error: ${res.status}`);
  return (await res.json()) as { items: EventRow[] };
}

export async function fetchFiles() {
  const res = await fetch('/api/files');
  if (!res.ok) throw new Error(`files error: ${res.status}`);
  return (await res.json()) as { files: string[] };
}

export async function fetchSource(path: string) {
  const usp = new URLSearchParams({ path });
  const res = await fetch(`/api/source?${usp.toString()}`);
  if (!res.ok) throw new Error(`source error: ${res.status}`);
  return (await res.json()) as { path: string; lines: string[] };
}



