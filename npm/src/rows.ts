// Rows as documents (DESIGN.md §17.8): a table is a directory, a row is
// `<table dir>/<id>/row.toml` — flat `key = value` lines that riftpipe merges
// PER FIELD (concurrent edits to different fields of one row both survive).
// Text fields that need a character-level merge live next to it as
// `<table dir>/<id>/<field>.md`; any other files may live under `<id>/` too.
//
// This module is platform-neutral (zero imports, no DOM or Node APIs) and runs
// over any injected file API — the browser's wasm file exports, or a Node
// `fs` wrapper — so browser apps import `riftpipe/rows` (never the root entry,
// which pulls in Node modules). Its value codec and query order mirror the
// native `riftpipe query` (`src/file_types/record/rows.rs`).

/** The file operations a {@link Table} needs. `isDeleted` (a tombstone, not merely absent)
 *  enables {@link Table.leftovers}; `isFile` lets binary files (whose text `read` is `null`)
 *  count as files. */
export interface FileApi {
  read(p: string): Promise<string | null>;
  write(p: string, c: string): Promise<void>;
  remove(p: string): Promise<boolean>;
  list(p: string): Promise<string[]>;
  isDeleted?(p: string): Promise<boolean>;
  isFile?(p: string): Promise<boolean>;
}
export type FieldType = "string" | "int" | "float" | "bool";
export type Value = string | number | boolean;
/** Query hints for one table (the `[[table]]` shape of `riftpipe.toml`); they never affect sync. */
export interface TableSpec {
  name: string;
  dir?: string;
  fields?: Record<string, FieldType>;
  text?: string[];
  index?: string[];
}
export interface Row {
  id: string;
  fields: Record<string, Value>;
}
export interface Query {
  where?: Record<string, Value>;
  sort?: string;
  desc?: boolean;
  limit?: number;
}

export const ROW_FILE = "row.toml";

const ID_RE = /^[A-Za-z0-9_-]{1,64}$/;
const KEY_RE = /^[A-Za-z0-9_-]+$/;
const INT_RE = /^[+-]?\d+$/;
const FLOAT_RE = /^[+-]?(\d+\.\d*|\.\d+|\d+)([eE][+-]?\d+)?$/;

/** A row id: 1–64 of `A-Z a-z 0-9 _ -`. */
export function isValidId(id: string): boolean {
  return ID_RE.test(id);
}

/** A field name the helpers write: `A-Z a-z 0-9 _ -`. */
export function isValidKey(k: string): boolean {
  return KEY_RE.test(k);
}

/** A fresh row id: `prefix` + 16 hex chars (crypto randomness when available). */
export function newId(prefix = ""): string {
  const bytes = new Uint8Array(8);
  const c = (globalThis as { crypto?: { getRandomValues?(a: Uint8Array): Uint8Array } }).crypto;
  if (c?.getRandomValues) c.getRandomValues(bytes);
  else for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
  let hex = "";
  for (const b of bytes) hex += b.toString(16).padStart(2, "0");
  return prefix + hex;
}

function isQuoted(s: string): boolean {
  return s.length >= 2 && s.startsWith('"') && s.endsWith('"');
}

function unescape(inner: string): string {
  let out = "";
  for (let i = 0; i < inner.length; i++) {
    const c = inner[i];
    if (c !== "\\") {
      out += c;
      continue;
    }
    if (i + 1 >= inner.length) {
      out += "\\";
      break;
    }
    const n = inner[++i];
    out += n === "n" ? "\n" : n === "r" ? "\r" : n === "t" ? "\t" : n;
  }
  return out;
}

function escape(s: string): string {
  return s
    .replace(/\\/g, "\\\\")
    .replace(/"/g, '\\"')
    .replace(/\n/g, "\\n")
    .replace(/\r/g, "\\r")
    .replace(/\t/g, "\\t");
}

/** Encode one value as its `row.toml` text. A typed value must fit `t` (else `TypeError`); an
 *  `int` must be a safe integer and a `float` finite (else `RangeError`). An integral float
 *  renders with `.0`. Untyped, the encoding follows `typeof`. */
export function encodeValue(v: Value, t?: FieldType): string {
  if (t !== undefined) {
    const want = t === "string" ? "string" : t === "bool" ? "boolean" : "number";
    if (typeof v !== want) throw new TypeError(`expected a ${t}, got ${typeof v}`);
  }
  if (typeof v === "string") return `"${escape(v)}"`;
  if (typeof v === "boolean") return v ? "true" : "false";
  const kind = t ?? (Number.isSafeInteger(v) ? "int" : "float");
  if (kind === "int") {
    if (!Number.isSafeInteger(v)) throw new RangeError(`not a safe integer: ${v}`);
    return String(v);
  }
  if (!Number.isFinite(v)) throw new RangeError(`not a finite number: ${v}`);
  return Number.isInteger(v) ? v.toFixed(1) : String(v);
}

/** Decode one raw value (trimmed first). Typed: a value that doesn't fit `t` is `null`.
 *  Untyped, in order: quoted → string; `true`/`false` → bool; an int literal → number when it is
 *  a safe integer (else the raw string); a float literal → number; else the raw string. */
export function decodeValue(raw: string, t?: FieldType): Value | null {
  const s = raw.trim();
  if (t === "string") return isQuoted(s) ? unescape(s.slice(1, -1)) : s;
  if (t === "int") {
    if (!INT_RE.test(s)) return null;
    const n = Number(s);
    return Number.isSafeInteger(n) ? n : null;
  }
  if (t === "float") {
    if (!FLOAT_RE.test(s)) return null;
    const n = Number(s);
    return Number.isFinite(n) ? n : null;
  }
  if (t === "bool") return s === "true" ? true : s === "false" ? false : null;
  if (isQuoted(s)) return unescape(s.slice(1, -1));
  if (s === "true" || s === "false") return s === "true";
  if (INT_RE.test(s)) {
    const n = Number(s);
    return Number.isSafeInteger(n) ? n : s;
  }
  if (FLOAT_RE.test(s)) {
    const n = Number(s);
    return Number.isFinite(n) ? n : s;
  }
  return s;
}

/** `row.toml` text as raw `key → value text`, exactly as riftpipe's core parses it (split at the
 *  first `=`, both sides trimmed; blank, comment and malformed lines skipped; a later duplicate
 *  wins). Prototype-less, so a `__proto__` / `constructor` field is just a key. */
export function parseRawRow(text: string): Record<string, string> {
  const out: Record<string, string> = Object.create(null);
  for (let line of text.split("\n")) {
    if (line.endsWith("\r")) line = line.slice(0, -1);
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const k = line.slice(0, eq).trim();
    if (!k || k.startsWith("#")) continue;
    out[k] = line.slice(eq + 1).trim();
  }
  return out;
}

/** Parse `row.toml` text ({@link parseRawRow}), typing each value by `spec`'s hints where it fits
 *  (hints never lose data: a misfit decodes untyped). */
export function parseRow(text: string, spec?: TableSpec): Record<string, Value> {
  const out: Record<string, Value> = Object.create(null);
  const raw = parseRawRow(text);
  for (const k of Object.keys(raw)) out[k] = decodeValue(raw[k], spec?.fields?.[k]) ?? (decodeValue(raw[k]) as Value);
  return out;
}

/** Serialize fields as canonical `row.toml` text — keys sorted, `key = value` lines — exactly the
 *  bytes riftpipe materializes after a merge, so the local file matches what peers see. */
export function serializeRow(fields: Record<string, Value>, spec?: TableSpec): string {
  const keys = Object.keys(fields);
  for (const k of keys) if (!isValidKey(k)) throw new Error("invalid field name: " + k);
  keys.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  return keys.map((k) => `${k} = ${encodeValue(fields[k], spec?.fields?.[k])}\n`).join("");
}

function indexKey(v: Value): string {
  return typeof v + ":" + String(v);
}

function compareValues(a: Value, b: Value): number {
  if (typeof a === "number" && typeof b === "number") return a < b ? -1 : a > b ? 1 : 0;
  const x = String(a);
  const y = String(b);
  return x < y ? -1 : x > y ? 1 : 0;
}

/** A table of rows over a {@link FileApi}. Reads always go to the file API; {@link query} keeps
 *  an in-memory cache + equality indexes (`spec.index`) that stay coherent only if the app
 *  calls {@link refresh} from its change watcher. One local writer, so no locking: the only
 *  hazard is read-modify-write, which {@link patch} keeps to one read followed by one write. */
export class Table {
  readonly spec: TableSpec;
  readonly dir: string;
  private readonly fs: FileApi;
  private cache: Map<string, Row> | null = null;
  private loading: Promise<Map<string, Row>> | null = null;
  private indexes: Map<string, Map<string, Set<string>>> = new Map();

  constructor(fs: FileApi, spec: TableSpec) {
    this.fs = fs;
    this.spec = spec;
    this.dir = spec.dir ?? spec.name;
  }

  rowPath(id: string): string {
    this.checkId(id);
    return `${this.dir}/${id}/${ROW_FILE}`;
  }

  textPath(id: string, field: string): string {
    this.checkId(id);
    if (!isValidKey(field)) throw new Error("invalid field name: " + field);
    return `${this.dir}/${id}/${field}.md`;
  }

  /** Ids of the rows present (a valid-id directory holding `row.toml`), sorted. */
  async ids(): Promise<string[]> {
    return (await this.rowTexts()).map(([id]) => id);
  }

  /** Read a row from the file API (updating the query cache, if loaded); `null` if absent. */
  async get(id: string): Promise<Row | null> {
    const text = await this.fs.read(this.rowPath(id));
    const row = text === null ? null : { id, fields: parseRow(text, this.spec) };
    this.cacheSet(id, row);
    return row;
  }

  async all(): Promise<Row[]> {
    return (await this.rowTexts()).map(([id, text]) => {
      const row = { id, fields: parseRow(text, this.spec) };
      this.cacheSet(id, row);
      return row;
    });
  }

  /** Write a whole row (canonical form). */
  async put(id: string, fields: Record<string, Value>): Promise<Row> {
    const text = serializeRow(fields, this.spec);
    await this.fs.write(this.rowPath(id), text);
    const row = { id, fields: parseRow(text, this.spec) };
    this.cacheSet(id, row);
    return row;
  }

  /** Change some fields (`null` deletes one) — one read, then one write. Only the changed keys are
   *  encoded (and must be valid and fit their hints); every other key keeps its raw value text
   *  byte-for-byte, so riftpipe sees no edit there and never re-stamps it over a concurrent peer's
   *  edit of that field. Lines are written in key order. A missing row is created; a `row.toml` that
   *  is there but reads as `null` (twice) is never patched: it throws, writing nothing, since a row
   *  built from no fields would drop all the others. */
  async patch(id: string, changes: Record<string, Value | null>): Promise<Row> {
    const path = this.rowPath(id);
    const encoded: [string, string | null][] = Object.entries(changes).map(([k, v]) => {
      if (!isValidKey(k)) throw new Error("invalid field name: " + k);
      return [k, v === null ? null : encodeValue(v, this.spec.fields?.[k])];
    });
    const raw = parseRawRow(await this.rowTextToPatch(path));
    for (const [k, v] of encoded) {
      if (v === null) delete raw[k];
      else raw[k] = v;
    }
    const keys = Object.keys(raw).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    const text = keys.map((k) => `${k} = ${raw[k]}\n`).join("");
    await this.fs.write(path, text);
    const row = { id, fields: parseRow(text, this.spec) };
    this.cacheSet(id, row);
    return row;
  }

  /** Delete a row: its text fields first (so no peer renders a half-deleted row), then every
   *  other file under `<id>/` (sorted; `.wal` logs are append-only and stay), `row.toml` last. */
  async delete(id: string): Promise<void> {
    const base = `${this.dir}/${id}`;
    const rowPath = this.rowPath(id);
    const texts = (this.spec.text ?? []).map((f) => this.textPath(id, f));
    for (const p of texts) if (await this.isFile(p)) await this.fs.remove(p);
    const rest = (await this.filesUnder(base)).filter((p) => p !== rowPath && !texts.includes(p)).sort();
    for (const p of rest) await this.fs.remove(p);
    if ((await this.fs.read(rowPath)) !== null) await this.fs.remove(rowPath);
    this.cacheSet(id, null);
  }

  /** Rows whose `row.toml` is DELETED (a tombstone, not merely absent) but whose directory still
   *  holds files a concurrent edit kept — for the app to offer a cleanup. `[]` without
   *  `isDeleted`. */
  async leftovers(): Promise<string[]> {
    if (!this.fs.isDeleted) return [];
    const out: string[] = [];
    for (const name of await this.fs.list(this.dir)) {
      if (name.startsWith(".") || !isValidId(name)) continue;
      const rowPath = this.rowPath(name);
      if ((await this.fs.read(rowPath)) !== null || !(await this.fs.isDeleted(rowPath))) continue;
      if ((await this.filesUnder(`${this.dir}/${name}`)).length > 0) out.push(name);
    }
    return out.sort();
  }

  async readText(id: string, field: string): Promise<string | null> {
    return this.fs.read(this.textPath(id, field));
  }

  async writeText(id: string, field: string, text: string): Promise<void> {
    await this.fs.write(this.textPath(id, field), text);
  }

  /** Rows matching every `where` entry (`===`), sorted by `sort` (missing values last; numbers
   *  numerically, else as strings; ties by id; `desc` reverses present values only), then
   *  `limit`. The first call loads every row into the cache. */
  async query(q: Query = {}): Promise<Row[]> {
    const cache = await (this.loading ??= this.load());
    const where = Object.entries(q.where ?? {});
    const indexed = where.find(([k]) => this.indexes.has(k));
    let rows: Row[];
    if (indexed) {
      const ids = this.indexes.get(indexed[0])!.get(indexKey(indexed[1])) ?? new Set<string>();
      rows = [...ids].map((id) => cache.get(id)!);
    } else {
      rows = [...cache.values()];
    }
    rows = rows.filter((r) => where.every(([k, v]) => r.fields[k] === v));
    const key = q.sort;
    const byId = (a: Row, b: Row) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
    rows.sort((a, b) => {
      if (key === undefined) return byId(a, b);
      const x = a.fields[key];
      const y = b.fields[key];
      if (x === undefined && y === undefined) return byId(a, b);
      if (x === undefined) return 1;
      if (y === undefined) return -1;
      const o = compareValues(x, y);
      return (q.desc ? -o : o) || byId(a, b);
    });
    return q.limit === undefined ? rows : rows.slice(0, q.limit);
  }

  /** A changed `path` (from the app's change watcher): if it is under `<dir>/<id>/`, re-read that
   *  row into the query cache (or drop it when `row.toml` is gone) and return the id; else `null`. */
  async refresh(path: string): Promise<string | null> {
    if (!path.startsWith(this.dir + "/")) return null;
    const rest = path.slice(this.dir.length + 1);
    const slash = rest.indexOf("/");
    if (slash < 0) return null;
    const id = rest.slice(0, slash);
    if (!isValidId(id)) return null;
    if (this.cache) await this.get(id);
    return id;
  }

  private checkId(id: string): void {
    if (!isValidId(id)) throw new Error("invalid row id: " + id);
  }

  /** `row.toml` text for {@link patch}: `""` when there is no row file. A `null` read of a file
   *  `isFile` says is there is read once more (a row created meanwhile); still `null`, it throws.
   *  Without `isFile`, a `null` read counts as no row. */
  private async rowTextToPatch(path: string): Promise<string> {
    const text = await this.fs.read(path);
    if (text !== null) return text;
    if (!this.fs.isFile || !(await this.fs.isFile(path))) return "";
    const again = await this.fs.read(path);
    if (again !== null) return again;
    throw new Error(`can't read ${path}, which is there: not patching a row whose fields couldn't be read`);
  }

  private async isFile(p: string): Promise<boolean> {
    return this.fs.isFile ? await this.fs.isFile(p) : (await this.fs.read(p)) !== null;
  }

  /** Every file under `dir` (recursive), skipping dot entries and `.wal` logs. */
  private async filesUnder(dir: string): Promise<string[]> {
    const out: string[] = [];
    for (const name of await this.fs.list(dir)) {
      if (name.startsWith(".")) continue;
      const p = `${dir}/${name}`;
      if (await this.isFile(p)) {
        if (!p.endsWith(".wal")) out.push(p);
      } else {
        out.push(...(await this.filesUnder(p)));
      }
    }
    return out;
  }

  /** `[id, row.toml text]` of every row present (a valid-id directory holding `row.toml`), sorted
   *  by id — each row read once. */
  private async rowTexts(): Promise<[string, string][]> {
    const out: [string, string][] = [];
    for (const name of await this.fs.list(this.dir)) {
      if (name.startsWith(".") || !isValidId(name)) continue;
      const text = await this.fs.read(this.rowPath(name));
      if (text !== null) out.push([name, text]);
    }
    return out.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
  }

  /** Load every row into the cache — once (`query` memoizes the promise). Rows written or
   *  refreshed while it runs are already in the cache and keep their fresher state. */
  private async load(): Promise<Map<string, Row>> {
    const cache = new Map<string, Row>();
    this.indexes = new Map((this.spec.index ?? []).map((f) => [f, new Map<string, Set<string>>()]));
    this.cache = cache;
    for (const [id, text] of await this.rowTexts()) {
      if (!cache.has(id)) this.cacheSet(id, { id, fields: parseRow(text, this.spec) });
    }
    return cache;
  }

  private cacheSet(id: string, row: Row | null): void {
    if (!this.cache) return;
    const old = this.cache.get(id);
    if (old) {
      for (const [f, idx] of this.indexes) {
        const v = old.fields[f];
        if (v !== undefined) idx.get(indexKey(v))?.delete(id);
      }
    }
    if (row === null) {
      this.cache.delete(id);
      return;
    }
    this.cache.set(id, row);
    for (const [f, idx] of this.indexes) {
      const v = row.fields[f];
      if (v === undefined) continue;
      const k = indexKey(v);
      let ids = idx.get(k);
      if (!ids) idx.set(k, (ids = new Set()));
      ids.add(id);
    }
  }
}
