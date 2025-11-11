import initSqlJs, { SqlJsStatic, Database } from 'sql.js/dist/sql-wasm.js';
// Vite will bundle the wasm asset and give us a URL
// eslint-disable-next-line @typescript-eslint/ban-ts-comment
// @ts-ignore
import wasmUrl from 'sql.js/dist/sql-wasm.wasm?url';

let sqlP: Promise<SqlJsStatic> | null = null;
let dbP: Promise<Database> | null = null;

async function loadSql(): Promise<SqlJsStatic> {
  if (!sqlP) {
    sqlP = initSqlJs({
      // Use the bundled wasm URL (works reliably with Vite)
      locateFile: () => wasmUrl
    }) as unknown as Promise<SqlJsStatic>;
  }
  return sqlP;
}

export async function loadDatabase(): Promise<Database> {
  if (!dbP) {
    dbP = (async () => {
      console.log('[sqljs] initializing sql.js…');
      const SQL = await loadSql();
      console.log('[sqljs] fetching /api/db…');
      const resp = await fetch('/api/db').catch(async (e) => {
        console.warn('[sqljs] /api/db failed, trying /db', e);
        return await fetch('/db');
      }); // dev proxy or prod route
      if (!resp.ok) throw new Error(`db fetch error: ${resp.status}`);
      const buf = await resp.arrayBuffer();
      console.log('[sqljs] opening database, bytes=', buf.byteLength);
      const db = new SQL.Database(new Uint8Array(buf));
      console.log('[sqljs] database ready');
      return db;
    })();
  }
  return dbP;
}

export function all<T = any>(db: Database, sql: string, params: any[] = []): T[] {
  const stmt = db.prepare(sql);
  try {
    stmt.bind(params);
    const out: T[] = [];
    while (stmt.step()) {
      out.push(stmt.getAsObject() as T);
    }
    return out;
  } finally {
    stmt.free();
  }
}

export function get<T = any>(db: Database, sql: string, params: any[] = []): T | null {
  const rows = all<T>(db, sql, params);
  return rows.length > 0 ? rows[0] : null;
}


