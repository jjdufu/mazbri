import { formatDateTime } from "@/utils/format";


import type {
  AssertionSpec,
  CaptureSpec,
  ConnectorEndpoint,
  ConnectorRun,
  DraftGateItem,
  MultipartPartKind,
  MultipartPartSpec,
  StageResult,
  UpstreamTlsSpec,
  WorkbenchEnvEntry,
  WorkbenchEnvValue,
  WorkbenchMultiEnvDoc,
} from "@/api/upstream-connectors";

export const MASKED_SECRET_VALUE = "••••••••";

/** Hoppscotch Header List row. Edit-time truth is this array (order, dup keys, enabled, desc). Empty table is []. */
export type KvRow = {
  key: string;
  value: string;
  desc: string;
  enabled: boolean;
  /** Client Sortable key. Engine / maps ignore it. */
  uid?: string;
};

export function newKvUid(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `kv-${Date.now().toString(36)}-${Math.random().toString(16).slice(2)}`;
}

export const WRITE_METHODS = new Set(["POST", "PUT", "PATCH", "DELETE"]);
export const HTTP_METHOD_PRESETS = [
  "GET",
  "POST",
  "PUT",
  "PATCH",
  "DELETE",
  "HEAD",
  "OPTIONS",
  "CONNECT",
  "TRACE",
] as const;

export const HTTP_METHODS = [...HTTP_METHOD_PRESETS, "CUSTOM"] as const;
export const EGRESS_ADAPTERS = [
  "http_json",
  "http_envelope",
  "sign_form",
  "jsonrpc",
  "graphql",
  "grpc",
  "soap_xml",
  "ws_unary",
  "job_poll",
] as const;
export {
  AUTH_PICKER_IDS,
  AUTH_PROFILES,
  authFieldGroup,
  authPickerFromState,
  authProfileFromPicker,
  isSessionHttpAuthActive,
  sanitizeAuthSpec,
  visibleAuthPickers,
} from "./authMatrix";
export type { AuthFieldGroup, AuthPickerId, AuthProfileId } from "./authMatrix";
export const WRAP_OPTIONS = ["method_biz_content", "none"] as const;
export type SplitDirection = "horizontal" | "vertical";


export const CODE_FREE_UPSTREAM_TYPE = "transparent";
/** 后端 `PROBE_PATH_BYPASS_MGMT_PROBE`：经 bypass 管理探针的试运行，耗时为纯上游耗时。 */
export const BYPASS_MGMT_PROBE_PATH = "bypass_mgmt_probe";

export function isMicroserviceUpstream(d: {
  upstream_type?: string | null;
  config?: Record<string, unknown> | null;
}): boolean {
  if (d.upstream_type === "microservice") return true;
  return d.config?.upstream_type === "microservice";
}

export function asCodeFreeDraft<
  T extends { upstream_type: string; config?: Record<string, unknown> | null },
>(d: T): T {
  const config: Record<string, unknown> = { ...(d.config || {}) };
  config.upstream_type = CODE_FREE_UPSTREAM_TYPE;
  delete config.contract_id;
  return { ...d, upstream_type: CODE_FREE_UPSTREAM_TYPE, config };
}

export const ASSERT_TYPES = [
  "status_range",
  "status_in",
  "latency_ms_lte",
  "jsonpath_exists",
  "jsonpath_equals",
  "jsonpath_matches",
  "body_contains",
  "body_not_contains",
  "header_equals",
  "header_exists",
] as const;

export const STAGE_ORDER = [
  "validate",
  "ssrf",
  "auth",
  "request_transform",
  "upstream",
] as const;

export function emptyKvRow(): KvRow {
  return { key: "", value: "", desc: "", enabled: true, uid: newKvUid() };
}

export function normalizeKvRow(
  row: Partial<KvRow> & { key?: string; value?: string },
): KvRow {
  const uid = row.uid || newKvUid();
  if (!row.uid) {
    row.uid = uid;
  }
  return {
    key: row.key ?? "",
    value: row.value ?? "",
    desc: row.desc ?? "",
    enabled: row.enabled !== false,
    uid,
  };
}

export function isKvBlank(row: KvRow): boolean {
  return !row.key.trim() && !row.value.trim() && !row.desc.trim();
}

/**
 * Upgrade a map to rows. Empty map → one blank row (Hopp: Headers opens with one empty input).
 * Filled maps are 1:1 — do not append a trailing blank here. Interaction append lives in WorkbenchKvRows.
 */
export function mapToKv(obj?: Record<string, string> | null): KvRow[] {
  const rows = Object.entries(obj || {}).map(([key, value]) =>
    normalizeKvRow({ key, value, desc: "", enabled: true }),
  );
  return rows.length ? rows : [emptyKvRow()];
}

/** Drop stacked trailing blanks; never insert a blank. Empty stays []. */
export function collapseTrailingBlanks(rows: KvRow[]): KvRow[] {
  const next = rows.map(normalizeKvRow);
  while (
    next.length > 1 &&
    isKvBlank(next[next.length - 1]!) &&
    isKvBlank(next[next.length - 2]!)
  ) {
    next.pop();
  }
  return next;
}

/** Prefer stored entries (including []). Only fall back to map when entries is absent. */
export function entriesToKv(
  entries?: Array<Partial<KvRow>> | null,
  fallback?: Record<string, string> | null,
): KvRow[] {
  if (Array.isArray(entries)) {
    return collapseTrailingBlanks(entries.map(normalizeKvRow));
  }
  return mapToKv(fallback);
}

export function kvToEntries(rows: KvRow[]): KvRow[] {
  return rows.map(normalizeKvRow);
}

/** Load workbench_env: array of KvRow (incl. []) or v2 multi-env global rows. */
export function workbenchEnvToKv(value?: WorkbenchEnvValue | null): KvRow[] {
  if (!value) return [];
  if (Array.isArray(value)) return entriesToKv(value);
  return entriesToKv(value.global || []);
}

export type WorkbenchNamedEnvState = {
  id: string;
  name: string;
  rows: KvRow[];
};

export type WorkbenchEnvState = {
  activeEnvId: string | null;
  globalRows: KvRow[];
  environments: WorkbenchNamedEnvState[];
};

function newNamedEnvId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `env-${crypto.randomUUID().slice(0, 8)}`;
  }
  return `env-${Date.now().toString(36)}-${Math.random().toString(16).slice(2, 6)}`;
}

export function createNamedEnv(
  name: string,
  rows: KvRow[] = [],
): WorkbenchNamedEnvState {
  return {
    id: newNamedEnvId(),
    name: name.trim() || "default",
    rows: collapseTrailingBlanks(rows.map(normalizeKvRow)),
  };
}

export function normalizeWorkbenchEnvDoc(
  raw?: WorkbenchEnvValue | Record<string, unknown> | null,
): WorkbenchEnvState {
  if (!raw) {
    return { activeEnvId: null, globalRows: [], environments: [] };
  }
  if (Array.isArray(raw)) {
    return {
      activeEnvId: null,
      globalRows: entriesToKv(raw),
      environments: [],
    };
  }
  const obj = raw as Record<string, unknown>;
  const globalRows = Array.isArray(obj.global)
    ? entriesToKv(obj.global as WorkbenchEnvEntry[])
    : [];
  const rawEnvs = Array.isArray(obj.environments) ? obj.environments : [];
  const environments: WorkbenchNamedEnvState[] = rawEnvs
    .filter((item): item is Record<string, unknown> => Boolean(item && typeof item === "object"))
    .map((item, idx) => ({
      id:
        typeof item.id === "string" && item.id.trim()
          ? item.id.trim()
          : `env-${idx + 1}`,
      name:
        typeof item.name === "string" && item.name.trim()
          ? item.name.trim()
          : `env-${idx + 1}`,
      rows: Array.isArray(item.variables)
        ? entriesToKv(item.variables as WorkbenchEnvEntry[])
        : [],
    }));
  const rawActive =
    typeof obj.active_env_id === "string" && obj.active_env_id.trim()
      ? obj.active_env_id.trim()
      : null;
  const activeEnvId =
    rawActive && environments.some((e) => e.id === rawActive)
      ? rawActive
      : (environments[0]?.id ?? null);
  return { activeEnvId, globalRows, environments };
}

export function serializeWorkbenchEnvDoc(
  state: WorkbenchEnvState,
): WorkbenchMultiEnvDoc {
  const environments = state.environments.map((env, idx) => ({
    id: env.id.trim() || `env-${idx + 1}`,
    name: env.name.trim() || `env-${idx + 1}`,
    variables: kvToEntries(env.rows),
  }));
  const active =
    state.activeEnvId && environments.some((e) => e.id === state.activeEnvId)
      ? state.activeEnvId
      : null;
  return {
    version: 2,
    active_env_id: active,
    global: kvToEntries(state.globalRows),
    environments,
  };
}

export function resolveActiveEnvMap(
  state: WorkbenchEnvState,
): Record<string, string> {
  const out = kvToMap(state.globalRows);
  if (state.activeEnvId) {
    const hit = state.environments.find((e) => e.id === state.activeEnvId);
    if (hit) {
      Object.assign(out, kvToMap(hit.rows));
    }
  }
  return out;
}

export function mergeEnvWithCaptures(
  env: Record<string, string>,
  captures: Record<string, string>,
): Record<string, string> {
  const out: Record<string, string> = { ...env };
  for (const [k, v] of Object.entries(captures || {})) {
    const trimmed = k.trim();
    if (!trimmed) continue;
    out[`captures.${trimmed}`] = String(v ?? "");
  }
  return out;
}

export function exportWorkbenchEnvJson(
  state: WorkbenchEnvState,
  connectorName?: string,
): Record<string, unknown> {
  return {
    name: (connectorName || "workbench").trim() || "workbench",
    ...serializeWorkbenchEnvDoc(state),
  };
}

export function importWorkbenchEnvJson(
  rawText: string,
  prev?: WorkbenchEnvState,
): WorkbenchEnvState {
  const parsed: unknown = JSON.parse(rawText);
  if (!parsed || typeof parsed !== "object") {
    throw new Error("Invalid environment JSON");
  }
  if (Array.isArray(parsed)) {
    return normalizeWorkbenchEnvDoc(parsed as WorkbenchEnvEntry[]);
  }
  const obj = parsed as Record<string, unknown>;
  if (Array.isArray(obj.environments) || Array.isArray(obj.global)) {
    return normalizeWorkbenchEnvDoc(obj);
  }
  const base: WorkbenchEnvState = prev
    ? {
        activeEnvId: prev.activeEnvId,
        globalRows: [...prev.globalRows],
        environments: prev.environments.map((e) => ({
          ...e,
          rows: [...e.rows],
        })),
      }
    : { activeEnvId: null, globalRows: [], environments: [] };

  // Postman environment format: { name, values: [{ key, value, enabled }] }
  if (Array.isArray(obj.values)) {
    const envName =
      typeof obj.name === "string" && obj.name.trim()
        ? obj.name.trim()
        : "postman";
    const rows = (obj.values as Array<Record<string, unknown>>).map((v) =>
      normalizeKvRow({
        key: String(v.key ?? ""),
        value: String(v.value ?? ""),
        desc: typeof v.description === "string" ? v.description : "",
        enabled: v.enabled !== false,
      }),
    );
    const created = createNamedEnv(envName, rows);
    base.environments.push(created);
    base.activeEnvId = created.id;
    return base;
  }

  // Flat key-value object format: { BASE_HOST: "...", API_KEY: "..." }
  const flatRows: KvRow[] = [];
  for (const [k, v] of Object.entries(obj)) {
    if (!k.trim() || (v != null && typeof v === "object")) continue;
    flatRows.push(
      normalizeKvRow({
        key: k.trim(),
        value: v == null ? "" : String(v),
        enabled: true,
      }),
    );
  }
  const created = createNamedEnv("imported", flatRows);
  base.environments.push(created);
  base.activeEnvId = created.id;
  return base;
}

/** Egress / engine map only. Last duplicate key wins. Disabled and blank keys dropped. */
export function kvToMap(
  rows: Array<{ key?: string; value?: string; enabled?: boolean }>,
) {
  const out: Record<string, string> = {};
  for (const row of rows) {
    if (row.enabled === false) continue;
    const k = row.key?.trim();
    if (k) out[k] = row.value ?? "";
  }
  return out;
}

export function kvEnabledCount(rows: KvRow[]): number {
  return rows.filter((r) => r.enabled !== false && r.key.trim()).length;
}

export function duplicateKvKeys(rows: KvRow[]): string[] {
  const counts = new Map<string, number>();
  for (const row of rows) {
    const k = row.key.trim();
    if (!k) continue;
    counts.set(k, (counts.get(k) || 0) + 1);
  }
  return [...counts.entries()].filter(([, n]) => n > 1).map(([k]) => k);
}

export function stripEmptyKv<T extends { key?: string; value?: string; desc?: string }>(
  rows: T[],
): T[] {
  return rows.filter(
    (r) =>
      Boolean(r.key?.trim()) ||
      Boolean(r.value?.trim()) ||
      Boolean(r.desc?.trim()),
  );
}

export function serializeKvBulk(rows: KvRow[]): string {
  return stripEmptyKv(rows)
    .map((r) => {
      const core = r.desc.trim()
        ? `${r.key}: ${r.value} # ${r.desc}`
        : `${r.key}: ${r.value}`;
      return r.enabled === false ? `# ${core}` : core;
    })
    .join("\n");
}

export function parseKvBulk(text: string): KvRow[] {
  const parsed: KvRow[] = [];
  for (const line of text.split("\n")) {
    if (!line.trim()) continue;
    let enabled = true;
    let t = line.trim();
    if (t.startsWith("# ")) {
      enabled = false;
      t = t.slice(2);
    }
    const colon = t.indexOf(":");
    let key = "";
    let rest = "";
    if (colon >= 0) {
      key = t.slice(0, colon).trim();
      rest = t.slice(colon + 1);
      if (rest.startsWith(" ")) rest = rest.slice(1);
    } else {
      key = t.trim();
    }
    let value = rest;
    let desc = "";
    const hash = rest.indexOf(" # ");
    if (hash >= 0) {
      value = rest.slice(0, hash);
      desc = rest.slice(hash + 3);
    }
    parsed.push(normalizeKvRow({ key, value, desc, enabled }));
  }
  return parsed;
}

/** Merge URL search into existing query rows, keeping desc/enabled for matching keys. */
export function mergeQueryFromMap(
  query: Record<string, string>,
  prev: KvRow[],
): KvRow[] {
  const next: KvRow[] = [];
  const used = new Set<number>();
  for (const [k, v] of Object.entries(query)) {
    const idx = prev.findIndex((r, i) => !used.has(i) && r.key === k);
    if (idx >= 0) {
      used.add(idx);
      const old = prev[idx]!;
      next.push(
        normalizeKvRow({
          key: k,
          value: v,
          desc: old.desc,
          enabled: old.enabled,
        }),
      );
    } else {
      next.push(normalizeKvRow({ key: k, value: v }));
    }
  }
  for (let i = 0; i < prev.length; i++) {
    if (used.has(i)) continue;
    const r = prev[i]!;
    if ((r.enabled === false && r.key.trim()) || isKvBlank(r)) {
      next.push(normalizeKvRow(r));
    }
  }
  return collapseTrailingBlanks(next);
}

const METHOD_TOKEN_RE = /^[A-Z0-9+-]{1,16}$/;

export function isLegalHttpMethod(raw: string): boolean {
  const t = (raw || "").trim().toUpperCase();
  if (!t || t === "CUSTOM") return false;
  if (t.includes("://") || /[\s/?#]/.test(t)) return false;
  return METHOD_TOKEN_RE.test(t);
}

export function sanitizeHttpMethod(raw: string): string | null {
  const t = (raw || "").trim().toUpperCase();
  return isLegalHttpMethod(t) ? t : null;
}

export function displayMethodBadge(raw?: string): string {
  const t = (raw || "GET").trim().toUpperCase();
  if (isLegalHttpMethod(t)) return t;
  if (!t) return "GET";
  return t.slice(0, 8);
}

/** L1 tenant body: none = no business body; json = tenant JSON. Never a MIME. */
export type BodyContentType = "none" | "json";

export type BodyEncoding = "json" | "form" | "multipart" | "none";

export const MAX_MULTIPART_FILE_BYTES = 1024 * 1024;
export const MAX_MULTIPART_PARTS = 32;
export const MAX_OBJECT_FIELD_INDEX = 256;

export type FieldPathSegment =
  | { kind: "key"; key: string }
  | { kind: "index"; index: number };

const CONTROL_CHAR_RE = /[\x00-\x1f\x7f]/;

/**
 * Isomorphic with `mazbri_core::json_path::parse_object_field_path`.
 */
export function parseObjectFieldPath(raw: string): FieldPathSegment[] | null {
  const trimmed = (raw || "").trim();
  if (!trimmed || trimmed === "$" || trimmed === "$.") return null;
  if (CONTROL_CHAR_RE.test(trimmed)) return null;

  let rest: string;
  if (trimmed.startsWith("$.")) {
    rest = trimmed.slice(2);
  } else if (trimmed.startsWith("[") || trimmed.startsWith("$")) {
    return null;
  } else {
    rest = trimmed;
  }

  if (
    !rest ||
    rest.startsWith(".") ||
    rest.endsWith(".") ||
    rest.includes("..")
  ) {
    return null;
  }

  const parts = rest.split(".");
  const segments: FieldPathSegment[] = [];
  for (let segIdx = 0; segIdx < parts.length; segIdx += 1) {
    const part = parts[segIdx] || "";
    if (!part) return null;
    const bracketIdx = part.indexOf("[");
    if (bracketIdx >= 0) {
      const name = part.slice(0, bracketIdx);
      const tail = part.slice(bracketIdx + 1);
      if (segIdx === 0 && !name) return null;
      if (name.includes("]")) return null;
      if (!tail.endsWith("]")) return null;
      const idxStr = tail.slice(0, -1);
      if (!/^\d+$/.test(idxStr)) return null;
      const idx = Number(idxStr);
      if (!Number.isSafeInteger(idx) || idx > MAX_OBJECT_FIELD_INDEX) {
        return null;
      }
      if (name) segments.push({ kind: "key", key: name });
      segments.push({ kind: "index", index: idx });
    } else {
      if (part.includes("]")) return null;
      segments.push({ kind: "key", key: part });
    }
  }
  return segments.length > 0 ? segments : null;
}

export function validateObjectFieldPath(raw: string): boolean {
  return parseObjectFieldPath(raw) !== null;
}

export function getByObjectFieldPath(root: unknown, rawPath: string): unknown {
  const segments = parseObjectFieldPath(rawPath);
  if (!segments) return undefined;
  let current: unknown = root;
  for (const seg of segments) {
    if (current == null) return undefined;
    if (seg.kind === "key") {
      if (typeof current !== "object" || Array.isArray(current)) {
        return undefined;
      }
      current = (current as Record<string, unknown>)[seg.key];
    } else {
      if (!Array.isArray(current)) return undefined;
      current = current[seg.index];
    }
  }
  return current;
}

function writePathImmutable(
  current: unknown,
  segments: FieldPathSegment[],
  offset: number,
  nextValue: unknown,
): unknown {
  if (offset >= segments.length) {
    return nextValue === undefined ? "" : nextValue;
  }
  const seg = segments[offset]!;
  if (seg.kind === "key") {
    const baseObj =
      current && typeof current === "object" && !Array.isArray(current)
        ? { ...(current as Record<string, unknown>) }
        : {};
    baseObj[seg.key] = writePathImmutable(
      baseObj[seg.key],
      segments,
      offset + 1,
      nextValue,
    );
    return baseObj;
  }
  const baseArr = Array.isArray(current) ? [...current] : [];
  while (baseArr.length <= seg.index) {
    baseArr.push(null);
  }
  baseArr[seg.index] = writePathImmutable(
    baseArr[seg.index],
    segments,
    offset + 1,
    nextValue,
  );
  return baseArr;
}

export function setByObjectFieldPath(
  root: unknown,
  rawPath: string,
  nextValue: unknown,
): Record<string, unknown> {
  const baseObj =
    root && typeof root === "object" && !Array.isArray(root)
      ? { ...(root as Record<string, unknown>) }
      : {};
  const segments = parseObjectFieldPath(rawPath);
  if (!segments) return baseObj;
  return writePathImmutable(baseObj, segments, 0, nextValue) as Record<
    string,
    unknown
  >;
}

export function normalizeMultipartPartRow(
  row?: Partial<MultipartPartSpec> | null,
): MultipartPartSpec {
  const kind: MultipartPartKind =
    row?.kind === "file_base64" ? "file_base64" : "text";
  const base: MultipartPartSpec = {
    name: String(row?.name ?? ""),
    source_field: String(row?.source_field ?? ""),
    kind,
    required: row?.required !== false,
    uid: row?.uid || newKvUid(),
  };
  if (kind === "file_base64") {
    if (typeof row?.filename_field === "string" && row.filename_field) {
      base.filename_field = row.filename_field;
    }
    if (typeof row?.default_filename === "string" && row.default_filename) {
      base.default_filename = row.default_filename;
    }
    if (typeof row?.content_type === "string" && row.content_type) {
      base.content_type = row.content_type;
    }
  }
  return base;
}

export function normalizeMultipartPartList(
  rows?: MultipartPartSpec[] | null,
): MultipartPartSpec[] {
  if (!Array.isArray(rows)) return [];
  return rows.map(normalizeMultipartPartRow);
}

export function serializeMultipartParts(
  rows?: MultipartPartSpec[] | null,
): MultipartPartSpec[] {
  if (!Array.isArray(rows)) return [];
  return rows.map((row) => {
    const kind: MultipartPartKind =
      row?.kind === "file_base64" ? "file_base64" : "text";
    const out: MultipartPartSpec = {
      name: String(row?.name ?? ""),
      source_field: String(row?.source_field ?? ""),
      kind,
      required: row?.required !== false,
    };
    if (kind === "file_base64") {
      const fnField = String(row?.filename_field ?? "").trim();
      const defName = String(row?.default_filename ?? "").trim();
      const ct = String(row?.content_type ?? "").trim();
      if (fnField) out.filename_field = fnField;
      if (defName) out.default_filename = defName;
      if (ct) out.content_type = ct;
    }
    return out;
  });
}

export function estimateBase64DecodedBytes(raw: string): number {
  const trimmed = (raw || "").trim();
  if (!trimmed) return 0;
  let b64 = trimmed;
  if (/^data:/i.test(b64)) {
    const comma = b64.indexOf(",");
    if (comma >= 0) b64 = b64.slice(comma + 1);
  }
  const clean = b64.replace(/\s+/g, "");
  if (!clean) return 0;
  let pad = 0;
  if (clean.endsWith("==")) pad = 2;
  else if (clean.endsWith("=")) pad = 1;
  return Math.floor(((clean.length - pad) * 3) / 4);
}

export type EnvTextSegment =
  | { kind: "text"; text: string }
  | { kind: "var"; raw: string; name: string; found: boolean };

const INCOMPLETE_ENV_RE = /\{\{\s*([\w.-]*)$/;


export function incompleteEnvVar(
  text: string,
  caret: number,
): { start: number; prefix: string } | null {
  if (caret < 0 || caret > text.length) return null;
  const before = text.slice(0, caret);
  const m = INCOMPLETE_ENV_RE.exec(before);
  if (!m || m.index == null) return null;
  return { start: m.index, prefix: m[1] };
}

export function filterEnvKeys(
  env: Record<string, string>,
  prefix: string,
): string[] {
  const p = (prefix || "").toLowerCase();
  return Object.keys(env)
    .filter((k) => k && (!p || k.toLowerCase().startsWith(p)))
    .sort((a, b) => a.localeCompare(b));
}

export function applyEnvVarCompletion(
  text: string,
  caret: number,
  name: string,
): { text: string; caret: number } | null {
  const hit = incompleteEnvVar(text, caret);
  if (!hit || !name) return null;
  const insert = `{{${name}}}`;
  const next = `${text.slice(0, hit.start)}${insert}${text.slice(caret)}`;
  return { text: next, caret: hit.start + insert.length };
}


export function splitEnvText(
  input: string,
  env: Record<string, string>,
): EnvTextSegment[] {
  const re = /\{\{\s*([\w.-]+)\s*\}\}/g;
  const out: EnvTextSegment[] = [];
  let last = 0;
  let m: RegExpExecArray | null = re.exec(input);
  while (m) {
    if (m.index > last) {
      out.push({ kind: "text", text: input.slice(last, m.index) });
    }
    out.push({
      kind: "var",
      raw: m[0],
      name: m[1],
      found: Object.prototype.hasOwnProperty.call(env, m[1]),
    });
    last = m.index + m[0].length;
    m = re.exec(input);
  }
  if (last < input.length) {
    out.push({ kind: "text", text: input.slice(last) });
  }
  return out;
}

export function composeRequestUrl(
  base: string,
  path: string,
  query?: Record<string, string> | KvRow[],
): string {
  const b = (base || "").trim().replace(/\/+$/, "");
  let p = (path || "").trim();
  const qcut = p.indexOf("?");
  if (qcut >= 0) p = p.slice(0, qcut);
  if (p && !p.startsWith("/") && !/^https?:\/\//i.test(p)) p = `/${p}`;

  let joined: string;
  if (/^https?:\/\//i.test(p)) joined = p.replace(/\/+$/, "") || p;
  else if (!b) joined = p;
  else if (!p || p === "/") joined = b;
  else joined = `${b}${p.startsWith("/") ? p : `/${p}`}`;

  const qmap = Array.isArray(query) ? kvToMap(query) : query || {};
  const parts: string[] = [];
  for (const [k, v] of Object.entries(qmap)) {
    if (!k) continue;
    parts.push(`${encodeURIComponent(k)}=${encodeURIComponent(v ?? "")}`);
  }
  return parts.length ? `${joined}?${parts.join("&")}` : joined;
}

export function trySplitRequestUrl(
  url: string,
): { base: string; path: string; query: Record<string, string> } | null {
  const raw = (url || "").trim();
  if (!raw) return { base: "", path: "", query: {} };
  const query: Record<string, string> = {};
  if (/^https?:\/\//i.test(raw)) {
    try {
      const u = new URL(raw);
      if (!u.host) return null;
      u.searchParams.forEach((v, k) => {
        query[k] = v;
      });
      return { base: u.origin, path: u.pathname || "/", query };
    } catch {
      return null;
    }
  }
  const qi = raw.indexOf("?");
  const pathPart = (qi >= 0 ? raw.slice(0, qi) : raw) || "/";
  if (qi >= 0) {
    new URLSearchParams(raw.slice(qi + 1)).forEach((v, k) => {
      query[k] = v;
    });
  }
  return { base: "", path: pathPart, query };
}

export function sameStringMap(
  a?: Record<string, string> | null,
  b?: Record<string, string> | null,
): boolean {
  const left = a || {};
  const right = b || {};
  const keys = Object.keys(left);
  if (keys.length !== Object.keys(right).length) return false;
  return keys.every((k) => left[k] === right[k]);
}

export function applyEnv(input: string, env: Record<string, string>): string {
  if (!input || !input.includes("{{")) return input;
  return input.replace(/\{\{\s*([\w.-]+)\s*\}\}/g, (_, name: string) =>
    Object.prototype.hasOwnProperty.call(env, name) ? env[name] : `{{${name}}}`,
  );
}

export function applyEnvValue(
  value: unknown,
  env: Record<string, string>,
): unknown {
  if (typeof value === "string") {
    return value.includes("{{") ? applyEnv(value, env) : value;
  }
  if (Array.isArray(value)) {
    return value.map((item) => applyEnvValue(item, env));
  }
  if (value && typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      const nextKey = k.includes("{{") ? applyEnv(k, env) : k;
      out[nextKey] = applyEnvValue(v, env);
    }
    return out;
  }
  return value;
}

function collectTemplateStrings(value: unknown, parts: string[]): void {
  if (typeof value === "string") {
    if (value.includes("{{")) parts.push(value);
    return;
  }
  if (Array.isArray(value)) {
    for (const item of value) collectTemplateStrings(item, parts);
    return;
  }
  if (value && typeof value === "object") {
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      if (k.includes("{{")) parts.push(k);
      collectTemplateStrings(v, parts);
    }
  }
}

const EXECUTE_PLACEHOLDER_PREFIXES = ["request.", "response.", "credential."];

function isExecutePlaceholder(name: string): boolean {
  return EXECUTE_PLACEHOLDER_PREFIXES.some((p) => name.startsWith(p));
}

function pushKvParts(
  parts: string[],
  rows?: Array<{ key?: string; value?: string; enabled?: boolean }> | Record<string, string> | null,
) {
  if (!rows) return;
  if (Array.isArray(rows)) {
    for (const row of rows) {
      if (row.enabled === false) continue;
      if (row.key) parts.push(row.key);
      if (row.value) parts.push(row.value);
    }
    return;
  }
  for (const [k, v] of Object.entries(rows)) {
    parts.push(k, String(v ?? ""));
  }
}

/** WORKBENCH_ENV_SURFACE — keep in lockstep with mgmt `workbench_spec.rs`. */
export function workbenchEnvSurfaceParts(args: {
  upstreamUrl?: string | null;
  endpoint?: ConnectorEndpoint | null;
  authFlow?: {
    token_url?: string;
    method?: string;
    inject_to?: string;
    inject_key?: string;
    inject_value_format?: string;
    request_body_tpl?: string;
    headers?: Array<{ key?: string; value?: string; enabled?: boolean }>;
    credentials?: Array<{ key?: string; value?: string }>;
  } | null;
}): string[] {
  const parts: string[] = [];
  if (args.upstreamUrl) parts.push(args.upstreamUrl);
  const ep = args.endpoint;
  if (ep) {
    for (const s of [
      ep.path,
      ep.method,
      ep.operation,
      ep.wrap,
      ep.unwrap,
      ep.base_url,
    ]) {
      if (s) parts.push(s);
    }
    pushKvParts(parts, ep.header_entries || ep.headers);
    pushKvParts(parts, ep.query_entries || ep.query);
    if (ep.body != null) collectTemplateStrings(ep.body, parts);
    if (Array.isArray(ep.multipart_parts)) {
      for (const mp of ep.multipart_parts) {
        if (mp?.default_filename) parts.push(mp.default_filename);
        if (mp?.content_type) parts.push(mp.content_type);
      }
    }
    const gql = ep.graphql || {};
    if (typeof gql.document === "string") parts.push(gql.document);
    if (typeof gql.operation_name === "string") parts.push(gql.operation_name);
    pushKvParts(parts, gql.variables_map as Record<string, string> | undefined);
    pushKvParts(parts, gql.enum_map as Record<string, string> | undefined);
    const jp = ep.job_poll || {};
    if (typeof jp.submit_path === "string") parts.push(jp.submit_path);
    if (typeof jp.query_path === "string") parts.push(jp.query_path);
    const ws = ep.ws || {};
    if (typeof ws.path === "string") parts.push(ws.path);
    if (ep.soap) parts.push(JSON.stringify(ep.soap));
    if (ep.sign_form) parts.push(JSON.stringify(ep.sign_form));
    if (ep.crypto) parts.push(JSON.stringify(ep.crypto));
  }
  const auth = args.authFlow;
  if (auth) {
    let bodyTpl = auth.request_body_tpl || "";
    if (bodyTpl && Array.isArray(auth.credentials)) {
      for (const c of auth.credentials) {
        const ck = (c.key || "").trim();
        if (!ck) continue;
        const escaped = ck.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        bodyTpl = bodyTpl.replace(
          new RegExp(`\\{\\{\\s*${escaped}\\s*\\}\\}`, "g"),
          "",
        );
      }
    }
    for (const s of [
      auth.token_url,
      auth.method,
      auth.inject_to,
      auth.inject_key,
      auth.inject_value_format,
      bodyTpl,
    ]) {
      if (s) parts.push(s);
    }
    pushKvParts(parts, auth.headers);
  }
  return parts;
}

export function findUnresolvedVars(
  parts: Array<string | undefined | null>,
  env: Record<string, string>,
): string[] {
  const found = new Set<string>();
  for (const part of parts) {
    if (!part || !part.includes("{{")) continue;
    const re = /\{\{\s*([\w.-]+)\s*\}\}/g;
    let m: RegExpExecArray | null;
    while ((m = re.exec(part))) {
      const name = m[1];
      if (!name || isExecutePlaceholder(name)) continue;
      if (!Object.prototype.hasOwnProperty.call(env, name)) found.add(name);
    }
  }
  return [...found];
}

export function formatTime(iso: string) {
  try {
    return formatDateTime(iso);
  } catch {
    return iso;
  }
}


export function formatBytes(bytes: number): string {
  const n = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
  if (n < 1000) return `${Math.round(n)} B`;
  if (n < 1_000_000) return `${(n / 1000).toFixed(2)} KB`;
  return `${(n / 1_000_000).toFixed(2)} MB`;
}

export function byteSizeOf(text: string): number {
  return new TextEncoder().encode(text ?? "").byteLength;
}

export const JSON_TREE_MAX_DEPTH = 12;
export const JSON_TREE_MAX_NODES = 2000;

export function jsonTreeFits(
  value: unknown,
  maxDepth = JSON_TREE_MAX_DEPTH,
  maxNodes = JSON_TREE_MAX_NODES,
): boolean {
  let nodes = 0;
  function walk(v: unknown, depth: number): boolean {
    if (depth > maxDepth) return false;
    nodes += 1;
    if (nodes > maxNodes) return false;
    if (v && typeof v === "object") {
      const kids = Array.isArray(v) ? v : Object.values(v as Record<string, unknown>);
      for (const child of kids) {
        if (!walk(child, depth + 1)) return false;
      }
    }
    return true;
  }
  return walk(value, 0);
}

export type ResponseBodyKind = "json" | "xml" | "raw";

export function detectResponseBodyKind(
  body: string,
  adapter?: string,
  contentType?: string,
): ResponseBodyKind {
  const ct = (contentType || "").toLowerCase();
  if (ct.includes("xml") || ct.includes("html")) return "xml";
  if ((adapter || "") === "soap_xml") return "xml";
  const t = (body || "").trim();
  if (!t) return "raw";
  const looksLikeJsonContainer =
    (t.startsWith("{") && t.endsWith("}")) ||
    (t.startsWith("[") && t.endsWith("]"));
  if (ct.includes("json") || looksLikeJsonContainer) {
    try {
      JSON.parse(t);
      return "json";
    } catch {
      void 0;
    }
  }
  if (t.startsWith("<")) return "xml";
  return "raw";
}

export function tryParseJsonValue(raw: string): { ok: true; value: unknown } | { ok: false } {
  const t = (raw || "").trim();
  if (!t) return { ok: false };
  try {
    return { ok: true, value: JSON.parse(t) };
  } catch {
    return { ok: false };
  }
}

export function genSessionCode() {
  return `sess-${Date.now().toString(36)}`;
}

const PERSISTED_DRAFT_ID =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const NIL_UUID = "00000000-0000-0000-0000-000000000000";

export function isPersistedDraftId(id?: string | null): boolean {
  return Boolean(id && id !== NIL_UUID && PERSISTED_DRAFT_ID.test(id));
}

export function methodTone(method?: string): string {
  switch ((method || "GET").toUpperCase()) {
    case "GET":
      return "get";
    case "POST":
      return "post";
    case "PUT":
      return "put";
    case "PATCH":
      return "patch";
    case "DELETE":
      return "delete";
    case "HEAD":
      return "head";
    case "OPTIONS":
      return "options";
    default:
      return "default";
  }
}

export function methodColorVar(method?: string): string {
  return `var(--wb-method-${methodTone(method)})`;
}

export type AdapterBodyKind =
  | "json"
  | "form"
  | "xml"
  | "graphql"
  | "grpc"
  | "job_poll"
  | "soap_xml"
  | "ws_unary"
  | "jsonrpc"
  | "http_envelope";

export function adapterBodyKind(adapter?: string): AdapterBodyKind {
  switch (adapter) {
    case "sign_form":
      return "form";
    case "soap_xml":
      return "soap_xml";
    case "graphql":
      return "graphql";
    case "grpc":
      return "grpc";
    case "job_poll":
      return "job_poll";
    case "ws_unary":
      return "ws_unary";
    case "jsonrpc":
      return "jsonrpc";
    case "http_envelope":
      return "http_envelope";
    default:
      return "json";
  }
}

export function defaultBodyContentType(ep: {
  method?: string;
  adapter?: string;
  body_content_type?: string;
  body_encoding?: string;
}): BodyContentType {
  const stored = (ep.body_content_type || "").trim().toLowerCase();
  if (stored === "none") return "none";
  if (stored === "json") return "json";
  const enc = (ep.body_encoding || "").trim().toLowerCase();
  if (enc === "none") return "none";
  if (enc === "form" || enc === "json" || enc === "multipart") return "json";
  const method = (ep.method || "GET").toUpperCase();
  if (method === "GET" || method === "HEAD") return "none";
  return "json";
}

export function resolvedBodyEncoding(ep: {
  body_encoding?: string;
  body_content_type?: string;
  method?: string;
}): BodyEncoding {
  const enc = (ep.body_encoding || "").trim().toLowerCase();
  if (
    enc === "form" ||
    enc === "multipart" ||
    enc === "none" ||
    enc === "json"
  ) {
    return enc;
  }
  return defaultBodyContentType(ep) === "none" ? "none" : "json";
}

export function setTenantBodyKind(
  ep: ConnectorEndpoint,
  kind: BodyContentType,
) {
  ep.body_content_type = kind;
  if (kind === "none") {
    ep.body = null;
    ep.body_encoding = "none";
    return;
  }
  if (ep.body == null) ep.body = {};
  if ((ep.body_encoding || "").toLowerCase() === "none") {
    ep.body_encoding = "json";
  }
}

export function setBodyEncoding(ep: ConnectorEndpoint, enc: BodyEncoding) {
  ep.body_encoding = enc;
  if (enc === "none") {
    setTenantBodyKind(ep, "none");
    return;
  }
  if (enc === "multipart") {
    ep.content_type = "";
    ep.crypto = null;
    if (ep.wrap && ep.wrap !== "none") {
      ep.wrap = "none";
    }
    ep.body_content_type = "json";
    if (!ep.body || typeof ep.body !== "object" || Array.isArray(ep.body)) {
      ep.body = {};
    }
    if (!Array.isArray(ep.multipart_parts) || ep.multipart_parts.length === 0) {
      ep.multipart_parts = [
        normalizeMultipartPartRow({
          name: "",
          source_field: "",
          kind: "text",
          required: true,
        }),
      ];
    }
    return;
  }
  if (defaultBodyContentType(ep) === "none" || ep.body == null) {
    ep.body_content_type = "json";
    if (ep.body == null) ep.body = {};
  }
}

export function coerceEndpointJsonBody(ep: ConnectorEndpoint): boolean {
  if (ep.body == null || typeof ep.body !== "string") return true;
  const t = ep.body.trim();
  if (!t) {
    ep.body = defaultBodyContentType(ep) === "none" ? null : {};
    return true;
  }
  try {
    ep.body = JSON.parse(t);
    return true;
  } catch {
    return false;
  }
}

export function adapterBodyFilled(ep: ConnectorEndpoint): boolean {
  if (defaultBodyContentType(ep) === "none") return false;
  if (
    resolvedBodyEncoding(ep) === "multipart" &&
    Array.isArray(ep.multipart_parts) &&
    ep.multipart_parts.length > 0
  ) {
    return true;
  }
  if (adapterBodyKind(ep.adapter) === "graphql") {
    if (String(ep.graphql?.document ?? "").trim().length > 0) return true;
  }
  if (adapterBodyKind(ep.adapter) === "grpc" && ep.artifact_id) return true;
  if (ep.body == null) return false;
  if (typeof ep.body === "string") {
    const t = ep.body.trim();
    return t.length > 0 && t !== "{}";
  }
  try {
    return JSON.stringify(ep.body) !== "{}";
  } catch {
    return true;
  }
}

export function bodyToEditorText(
  body: unknown,
  kind: "json" | "xml",
): string {
  if (kind === "xml") {
    if (body == null) return "";
    return typeof body === "string" ? body : String(body);
  }
  if (body == null) return "";
  if (typeof body === "string") return body;
  try {
    return JSON.stringify(body, null, 2);
  } catch {
    return String(body);
  }
}

export function editorTextToBody(
  text: string,
  kind: "json" | "xml",
): unknown {
  if (kind === "xml") return text;
  const t = text.trim();
  if (!t) return undefined;
  try {
    return JSON.parse(t);
  } catch {
    return text;
  }
}

export function bodyAsFormRows(body: unknown): KvRow[] {
  if (body && typeof body === "object" && !Array.isArray(body)) {
    return mapToKv(recordFromUnknown(body));
  }
  if (typeof body === "string" && body.trim()) {
    try {
      const parsed = JSON.parse(body);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        return mapToKv(recordFromUnknown(parsed));
      }
    } catch {
      void 0;
    }
  }
  return [];
}

export function prettyJson(input: unknown): string {
  if (input == null) return "";
  if (typeof input === "string") {
    const t = input.trim();
    if (!t) return "";
    try {
      return JSON.stringify(JSON.parse(t), null, 2);
    } catch {
      return input;
    }
  }
  try {
    return JSON.stringify(input, null, 2);
  } catch {
    return String(input);
  }
}

export function tryParseJson(raw: string): unknown {
  const t = raw.trim();
  if (!t) return undefined;
  try {
    return JSON.parse(t);
  } catch {
    return raw;
  }
}

export function envFromRows(rows: KvRow[]): Record<string, string> {
  return kvToMap(rows);
}

export type ParsedImportEndpoint = {
  id: string;
  name: string;
  method: string;
  path: string;
  headers?: Record<string, string>;
  query?: Record<string, string>;
  body?: unknown;
  body_encoding?: BodyEncoding;
  body_content_type?: BodyContentType;
  multipart_parts?: MultipartPartSpec[];
  assertions: AssertionSpec[];
  gate: boolean;
  tag?: string;
};

export type ParsedImport = {
  name?: string;
  upstream_url?: string;
  endpoints: ParsedImportEndpoint[];
};

function defaultAssertions(): AssertionSpec[] {
  return [];
}

export function shellSplit(s: string): string[] {
  const out: string[] = [];
  let cur = "";
  let inSingle = false;
  let inDouble = false;
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c === "'" && !inDouble) {
      inSingle = !inSingle;
      continue;
    }
    if (c === '"' && !inSingle) {
      inDouble = !inDouble;
      continue;
    }
    if ((c === " " || c === "\t" || c === "\n" || c === "\r") && !inSingle && !inDouble) {
      if (cur) {
        out.push(cur);
        cur = "";
      }
      continue;
    }
    if (c === "\\" && !inSingle) {
      i += 1;
      if (i < s.length) cur += s[i];
      continue;
    }
    cur += c;
  }
  if (cur) out.push(cur);
  return out;
}

function sanitizeImportFieldKey(rawName: string): string {
  const trimmed = rawName.trim();
  if (validateObjectFieldPath(trimmed)) return trimmed;
  const cleaned = trimmed.replace(/[^a-zA-Z0-9_-]/g, "_");
  return cleaned || "field";
}

function extractFilenameBasename(rawPath: string): string | undefined {
  const unquoted = rawPath.trim().replace(/^["']|["']$/g, "");
  const parts = unquoted.split(/[\\/]/);
  const base = (parts[parts.length - 1] || "").trim();
  if (!base || base === "." || base === "..") return undefined;
  return base;
}

function stripContentTypeHeader(headers: Record<string, string>): void {
  for (const k of Object.keys(headers)) {
    if (k.trim().toLowerCase() === "content-type") {
      delete headers[k];
    }
  }
}

function parseCurlFormItem(
  spec: string,
  forceString: boolean,
  parts: MultipartPartSpec[],
  bodyMap: Record<string, unknown>,
): void {
  const eqIdx = spec.indexOf("=");
  if (eqIdx <= 0) return;
  const name = spec.slice(0, eqIdx).trim();
  const rhs = spec.slice(eqIdx + 1);
  if (!name) return;
  const sourceField = sanitizeImportFieldKey(name);

  if (!forceString && (rhs.startsWith("@") || rhs.startsWith("<"))) {
    const segs = rhs.slice(1).split(";");
    let defaultFilename = extractFilenameBasename(segs[0] || "");
    let contentType: string | undefined;
    for (let j = 1; j < segs.length; j += 1) {
      const opt = segs[j] || "";
      const oi = opt.indexOf("=");
      if (oi <= 0) continue;
      const ok = opt.slice(0, oi).trim().toLowerCase();
      const ov = opt.slice(oi + 1).trim().replace(/^["']|["']$/g, "");
      if (ok === "type" && ov) contentType = ov;
      else if (ok === "filename" && ov) {
        defaultFilename = extractFilenameBasename(ov);
      }
    }
    parts.push(
      normalizeMultipartPartRow({
        name,
        source_field: sourceField,
        kind: "file_base64",
        default_filename: defaultFilename,
        content_type: contentType,
        required: true,
      }),
    );
    if (!(sourceField in bodyMap)) bodyMap[sourceField] = "";
  } else {
    const val = forceString
      ? rhs
      : rhs.includes(";type=")
        ? rhs.slice(0, rhs.indexOf(";type="))
        : rhs;
    parts.push(
      normalizeMultipartPartRow({
        name,
        source_field: sourceField,
        kind: "text",
        required: true,
      }),
    );
    bodyMap[sourceField] = val;
  }
}

export function parseCurl(curl: string): ParsedImport {
  const tokens = shellSplit(curl.trim());
  let method = "GET";
  let url = "";
  const headers: Record<string, string> = {};
  let bodyRaw: string | undefined;
  const multipartParts: MultipartPartSpec[] = [];
  const multipartBody: Record<string, unknown> = {};

  for (let i = 0; i < tokens.length; i++) {
    const t = tokens[i];
    if (t === "curl") continue;
    if (t === "-X" || t === "--request") {
      method = (tokens[i + 1] || "GET").toUpperCase();
      i += 1;
      continue;
    }
    if (t === "-H" || t === "--header") {
      const h = tokens[i + 1] || "";
      const idx = h.indexOf(":");
      if (idx > 0) headers[h.slice(0, idx).trim()] = h.slice(idx + 1).trim();
      i += 1;
      continue;
    }
    if (t === "-F" || t === "--form" || t === "--form-string") {
      const spec = tokens[i + 1] || "";
      parseCurlFormItem(
        spec,
        t === "--form-string",
        multipartParts,
        multipartBody,
      );
      if (method === "GET") method = "POST";
      i += 1;
      continue;
    }
    if (t.startsWith("-F") && t.length > 2) {
      parseCurlFormItem(t.slice(2), false, multipartParts, multipartBody);
      if (method === "GET") method = "POST";
      continue;
    }
    if (t === "-d" || t === "--data" || t === "--data-raw" || t === "--data-binary") {
      bodyRaw = tokens[i + 1];
      if (method === "GET") method = "POST";
      i += 1;
      continue;
    }
    if (t.startsWith("-X") && t.length > 2) {
      method = t.slice(2).toUpperCase();
      continue;
    }
    if (!t.startsWith("-") && (t.startsWith("http://") || t.startsWith("https://"))) {
      url = t;
    }
  }
  if (!url) throw new Error("Cannot parse URL from cURL");

  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    throw new Error("Invalid URL");
  }
  const upstream_url = `${parsed.protocol}//${parsed.host}`;
  const path = parsed.pathname || "/";
  const query: Record<string, string> = {};
  parsed.searchParams.forEach((v, k) => {
    query[k] = v;
  });

  if (multipartParts.length > 0) {
    stripContentTypeHeader(headers);
    return {
      upstream_url,
      endpoints: [
        {
          id: "imported",
          name: `${method} ${path}`,
          method,
          path,
          headers,
          query,
          body: multipartBody,
          body_encoding: "multipart",
          body_content_type: "json",
          multipart_parts: multipartParts,
          assertions: defaultAssertions(),
          gate: true,
        },
      ],
    };
  }

  const body = bodyRaw != null ? tryParseJson(bodyRaw) : undefined;
  return {
    upstream_url,
    endpoints: [
      {
        id: "imported",
        name: `${method} ${path}`,
        method,
        path,
        headers,
        query,
        body,
        assertions: defaultAssertions(),
        gate: true,
      },
    ],
  };
}


export function tryParseCurlPaste(text: string): ParsedImport | null {
  const t = (text || "").trim();
  if (!/\bcurl\s/i.test(t)) return null;
  try {
    return parseCurl(t);
  } catch {
    return null;
  }
}

function parsePostmanUrl(url: unknown): {
  base: string;
  path: string;
  query: Record<string, string>;
} {
  const query: Record<string, string> = {};
  if (typeof url === "string") {
    try {
      const u = new URL(url);
      u.searchParams.forEach((v, k) => {
        query[k] = v;
      });
      return {
        base: `${u.protocol}//${u.host}`,
        path: u.pathname || "/",
        query,
      };
    } catch {
      return { base: "", path: "/", query };
    }
  }
  if (!url || typeof url !== "object") return { base: "", path: "/", query };
  const rec = url as Record<string, unknown>;
  let base = "";
  if (Array.isArray(rec.host)) {
    const host = rec.host.filter((x) => typeof x === "string").join(".");
    const protocol = String(rec.protocol || "https").replace(/:$/, "");
    base = `${protocol}://${host}`;
  }
  let path = "/";
  if (Array.isArray(rec.path)) {
    path = `/${rec.path.filter((x) => typeof x === "string").join("/")}`;
  } else if (typeof rec.path === "string") {
    path = rec.path.startsWith("/") ? rec.path : `/${rec.path}`;
  }
  if (Array.isArray(rec.query)) {
    for (const q of rec.query) {
      if (q && typeof q === "object") {
        const row = q as { key?: string; value?: string };
        if (row.key) query[row.key] = row.value ?? "";
      }
    }
  }
  return { base, path, query };
}

export function parsePostmanCollection(collection: unknown): ParsedImport {
  const root = (collection || {}) as Record<string, unknown>;
  const name =
    (root.info as { name?: string } | undefined)?.name || "Postman Import";
  const endpoints: ParsedImportEndpoint[] = [];
  let baseUrl = "";

  function walk(items: unknown, depth: number) {
    if (depth > 8 || !Array.isArray(items)) return;
    for (const item of items) {
      if (!item || typeof item !== "object") continue;
      const rec = item as Record<string, unknown>;
      if (rec.item) {
        walk(rec.item, depth + 1);
        continue;
      }
      const req = rec.request;
      if (!req) continue;
      const request =
        typeof req === "string"
          ? { method: "GET", url: req }
          : (req as Record<string, unknown>);
      const method = String(request.method || "GET").toUpperCase();
      const epName = String(rec.name || "request");
      const parsed = parsePostmanUrl(request.url);
      if (!baseUrl && parsed.base) baseUrl = parsed.base;
      const headers: Record<string, string> = {};
      if (Array.isArray(request.header)) {
        for (const h of request.header) {
          if (h && typeof h === "object") {
            const row = h as { key?: string; value?: string };
            if (row.key) headers[row.key] = row.value ?? "";
          }
        }
      }
      let body: unknown;
      let body_encoding: BodyEncoding | undefined;
      let body_content_type: BodyContentType | undefined;
      let multipart_parts: MultipartPartSpec[] | undefined;
      const bodyObj = request.body as
        | {
            mode?: string;
            raw?: string;
            formdata?: Array<{
              key?: string;
              value?: string;
              src?: string;
              type?: string;
              contentType?: string;
              disabled?: boolean;
            }>;
            urlencoded?: Array<{
              key?: string;
              value?: string;
              disabled?: boolean;
            }>;
          }
        | undefined;
      if (bodyObj?.mode === "formdata") {
        stripContentTypeHeader(headers);
        const parts: MultipartPartSpec[] = [];
        const formBody: Record<string, unknown> = {};
        for (const entry of bodyObj.formdata || []) {
          if (!entry || entry.disabled) continue;
          const name = (entry.key || "").trim();
          if (!name) continue;
          const sourceField = sanitizeImportFieldKey(name);
          if (entry.type === "file") {
            parts.push(
              normalizeMultipartPartRow({
                name,
                source_field: sourceField,
                kind: "file_base64",
                default_filename:
                  typeof entry.src === "string"
                    ? extractFilenameBasename(entry.src)
                    : undefined,
                content_type: entry.contentType?.trim() || undefined,
                required: true,
              }),
            );
            if (!(sourceField in formBody)) formBody[sourceField] = "";
          } else {
            parts.push(
              normalizeMultipartPartRow({
                name,
                source_field: sourceField,
                kind: "text",
                required: true,
              }),
            );
            formBody[sourceField] = entry.value ?? "";
          }
        }
        body_encoding = "multipart";
        body_content_type = "json";
        multipart_parts = parts;
        body = formBody;
      } else if (bodyObj?.mode === "urlencoded") {
        const formBody: Record<string, string> = {};
        for (const entry of bodyObj.urlencoded || []) {
          if (!entry || entry.disabled || !entry.key) continue;
          formBody[entry.key] = entry.value ?? "";
        }
        body_encoding = "form";
        body_content_type = "json";
        body = formBody;
      } else if (bodyObj?.raw) {
        body = tryParseJson(bodyObj.raw);
      }
      endpoints.push({
        id: `ep-${endpoints.length + 1}`,
        name: epName,
        method,
        path: parsed.path,
        headers,
        query: parsed.query,
        body,
        ...(body_encoding ? { body_encoding } : {}),
        ...(body_content_type ? { body_content_type } : {}),
        ...(multipart_parts ? { multipart_parts } : {}),
        assertions: defaultAssertions(),
        gate: true,
      });
    }
  }
  walk(root.item, 0);
  return {
    name,
    upstream_url: baseUrl || undefined,
    endpoints,
  };
}

export function parseOpenApiDocument(document: unknown): ParsedImport {
  const root = (document || {}) as Record<string, unknown>;
  const info = (root.info || {}) as { title?: string };
  const name = info.title || "OpenAPI Import";
  let upstream_url: string | undefined;
  if (Array.isArray(root.servers) && root.servers[0]) {
    const u = (root.servers[0] as { url?: string }).url;
    if (u) upstream_url = u.replace(/\/$/, "");
  }
  const endpoints: ParsedImportEndpoint[] = [];
  const paths = (root.paths || {}) as Record<string, unknown>;
  const methods = ["get", "post", "put", "patch", "delete", "head", "options"];
  for (const [path, item] of Object.entries(paths)) {
    if (!item || typeof item !== "object") continue;
    const obj = item as Record<string, unknown>;
    for (const method of methods) {
      const op = obj[method];
      if (!op || typeof op !== "object") continue;
      const rec = op as {
        operationId?: string;
        summary?: string;
        tags?: unknown;
      };
      endpoints.push({
        id: `${method}-${endpoints.length + 1}`,
        name: rec.operationId || rec.summary || method,
        method: method.toUpperCase(),
        path,
        assertions: defaultAssertions(),
        gate: true,
        tag: firstOpenApiTag(rec.tags),
      });
    }
  }
  endpoints.sort((a, b) => {
    const ta = a.tag || "\uFFFF";
    const tb = b.tag || "\uFFFF";
    if (ta !== tb) return ta.localeCompare(tb);
    return 0;
  });
  return { name, upstream_url, endpoints };
}

export function firstOpenApiTag(tags: unknown): string | undefined {
  if (!Array.isArray(tags)) return undefined;
  for (const t of tags) {
    if (typeof t === "string" && t.trim()) return t.trim();
  }
  return undefined;
}

export function defaultGraphqlSpec(): Record<string, unknown> {
  return {
    document: "",
    operation_name: "",
    variables_map: {},
    enum_map: {},
  };
}

export function defaultJobPollSpec(): Record<string, unknown> {
  return {
    submit_path: "",
    query_path: "/jobs/{job_id}",
    job_id_jsonpath: "$.job_id",
  };
}

export function defaultSoapSpec(): Record<string, unknown> {
  return {
    field_map: {},
    number_fields: [],
  };
}

export function defaultWsUnarySpec(ep?: ConnectorEndpoint): Record<string, unknown> {
  const path = (ep?.ws as { path?: string } | undefined)?.path
    || (ep?.path || "").trim()
    || "/";
  return {
    path,
    auth_in: [],
  };
}

/** 与 mazbri-core `validate_adapter_options` / `requires_operation` 同源的缺失字段列表。 */
export type MissingAdapterField = {
  path: string;
  labelKey: string;
};

export function listMissingAdapterFields(
  ep: ConnectorEndpoint,
): MissingAdapterField[] {
  const adapter = (ep.adapter || "http_json").trim();
  const missing: MissingAdapterField[] = [];
  const op = (ep.operation || "").trim();
  // AdapterKind::requires_operation — 除 http_json 外全部需要 operation
  if (adapter !== "http_json" && !op) {
    missing.push({ path: "operation", labelKey: "upstreamConnector.operation" });
  }

  switch (adapter) {
    case "http_json": {
      if (resolvedBodyEncoding(ep) === "multipart") {
        const method = (ep.method || "GET").trim().toUpperCase();
        if (!["POST", "PUT", "PATCH"].includes(method)) {
          missing.push({
            path: "request.method",
            labelKey: "upstreamConnector.multipartMethodUnsupported",
          });
        }
        const parts = Array.isArray(ep.multipart_parts)
          ? ep.multipart_parts
          : [];
        const seen = new Set<string>();
        let partsInvalid =
          parts.length === 0 || parts.length > MAX_MULTIPART_PARTS;
        for (const part of parts) {
          const name = part?.name ?? "";
          if (
            !name ||
            !name.trim() ||
            CONTROL_CHAR_RE.test(name) ||
            /["\\\r\n]/.test(name) ||
            seen.has(name)
          ) {
            partsInvalid = true;
            break;
          }
          seen.add(name);
          if (!validateObjectFieldPath(part?.source_field || "")) {
            partsInvalid = true;
            break;
          }
          if (
            part?.kind === "file_base64" &&
            part.filename_field?.trim() &&
            !validateObjectFieldPath(part.filename_field)
          ) {
            partsInvalid = true;
            break;
          }
        }
        if (partsInvalid) {
          missing.push({
            path: "request.multipart_parts",
            labelKey: "upstreamConnector.multipartPartsInvalid",
          });
        }
      }
      break;
    }
    case "http_envelope": {
      if (!(ep.wrap || "").trim()) {
        missing.push({ path: "request.wrap", labelKey: "upstreamConnector.wrap" });
      }
      if (!(ep.unwrap || "").trim()) {
        missing.push({ path: "response.unwrap", labelKey: "upstreamConnector.unwrap" });
      }
      break;
    }
    case "soap_xml": {
      if (!ep.soap || typeof ep.soap !== "object") {
        missing.push({ path: "soap", labelKey: "upstreamConnector.soapSection" });
      }
      break;
    }
    case "jsonrpc": {
      // method = operation；id 由 runtime request_id 自动填
      break;
    }
    case "ws_unary": {
      const ws = (ep.ws || {}) as Record<string, unknown>;
      if (!(String(ws.path ?? "").trim())) {
        missing.push({ path: "ws.path", labelKey: "upstreamConnector.wsPath" });
      }
      if (!(ep.wrap || "").trim()) {
        missing.push({ path: "request.wrap", labelKey: "upstreamConnector.wrap" });
      }
      const authIn = ws.auth_in;
      if (Array.isArray(authIn)) {
        for (const loc of authIn) {
          const s = String(loc);
          if (s && !["header", "query", "first_frame"].includes(s)) {
            missing.push({ path: "ws.auth_in", labelKey: "upstreamConnector.wsAuthIn" });
            break;
          }
        }
      }
      break;
    }
    case "graphql": {
      if (!String(ep.graphql?.document ?? "").trim()) {
        missing.push({ path: "graphql.document", labelKey: "upstreamConnector.graphqlDocument" });
      }
      break;
    }
    case "grpc": {
      if (!(ep.artifact_id || "").trim()) {
        missing.push({ path: "artifact_id", labelKey: "upstreamConnector.artifactId" });
      }
      break;
    }
    case "job_poll": {
      const jp = (ep.job_poll || {}) as Record<string, unknown>;
      if (!String(jp.query_path ?? "").trim()) {
        missing.push({ path: "job_poll.query_path", labelKey: "upstreamConnector.jobQueryPath" });
      }
      if (!String(jp.job_id_jsonpath ?? "").trim()) {
        missing.push({ path: "job_poll.job_id_jsonpath", labelKey: "upstreamConnector.jobIdPath" });
      }
      break;
    }
    default:
      break;
  }

  return missing;
}

export function ensureEndpointAdapterFields(ep: ConnectorEndpoint): ConnectorEndpoint {
  const adapter = ep.adapter || "http_json";
  ep.adapter = adapter;
  if (adapter === "graphql") {
    ep.graphql = { ...defaultGraphqlSpec(), ...(ep.graphql || {}) };
  }
  if (adapter === "job_poll") {
    ep.job_poll = { ...defaultJobPollSpec(), ...(ep.job_poll || {}) };
  }
  if (adapter === "soap_xml") {
    ep.soap = { ...defaultSoapSpec(), ...(ep.soap || {}) };
  }
  if (adapter === "ws_unary") {
    ep.ws = { ...defaultWsUnarySpec(ep), ...(ep.ws || {}) };
    if (!(ep.wrap || "").trim()) {
      ep.wrap = "none";
    }
  }
  if (adapter === "http_envelope") {
    if (!(ep.wrap || "").trim()) {
      ep.wrap = "method_biz_content";
    }
  }
  if (!ep.auth) ep.auth = { profile: "none" };
  return ep;
}

export function normalizeCaptureRow(
  row?: Partial<CaptureSpec> | null,
): CaptureSpec {
  return {
    name: String(row?.name ?? ""),
    path: String(row?.path ?? ""),
    uid: row?.uid || newKvUid(),
  };
}

export function normalizeCaptureList(
  rows?: CaptureSpec[] | null,
): CaptureSpec[] {
  if (!Array.isArray(rows)) return [];
  return rows.map(normalizeCaptureRow);
}

export function serializeCaptureList(
  rows?: CaptureSpec[] | null,
): Array<{ name: string; path: string }> {
  if (!Array.isArray(rows)) return [];
  return rows
    .map((r) => ({
      name: String(r?.name ?? "").trim(),
      path: String(r?.path ?? "").trim(),
    }))
    .filter((r) => Boolean(r.name && r.path));
}

export function workbenchStaticEnvSurfaceParts(args: {
  upstreamUrl?: string | null;
  endpoint?: ConnectorEndpoint | null;
  authFlow?: {
    token_url?: string;
    method?: string;
    inject_to?: string;
    inject_key?: string;
    inject_value_format?: string;
    request_body_tpl?: string;
    headers?: Array<{ key?: string; value?: string; enabled?: boolean }>;
    credentials?: Array<{ key?: string; value?: string }>;
  } | null;
}): string[] {
  const ep = args.endpoint ? { ...args.endpoint, body: undefined } : null;
  return workbenchEnvSurfaceParts({
    upstreamUrl: args.upstreamUrl,
    endpoint: ep,
    authFlow: args.authFlow,
  });
}

export function findStaticCapturePlaceholders(args: {
  upstreamUrl?: string | null;
  endpoint?: ConnectorEndpoint | null;
  authFlow?: {
    token_url?: string;
    method?: string;
    inject_to?: string;
    inject_key?: string;
    inject_value_format?: string;
    request_body_tpl?: string;
    headers?: Array<{ key?: string; value?: string; enabled?: boolean }>;
    credentials?: Array<{ key?: string; value?: string }>;
  } | null;
}): string[] {
  const parts = workbenchStaticEnvSurfaceParts(args);
  const found = new Set<string>();
  const re = /\{\{\s*(captures\.[\w.-]+)\s*\}\}/g;
  for (const part of parts) {
    if (!part || !part.includes("{{")) continue;
    re.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = re.exec(part))) {
      if (m[1]) found.add(m[1]);
    }
  }
  return [...found];
}

export type TlsFormState = {
  enabled: boolean;
  insecure_skip_verify: boolean;
  ca_cert: string;
  client_cert: string;
  client_key: string;
  has_saved_key: boolean;
};

export function emptyTlsForm(): TlsFormState {
  return {
    enabled: false,
    insecure_skip_verify: false,
    ca_cert: "",
    client_cert: "",
    client_key: "",
    has_saved_key: false,
  };
}

export function tlsSpecToForm(
  raw?: UpstreamTlsSpec | Record<string, unknown> | null,
): TlsFormState {
  if (!raw || typeof raw !== "object") return emptyTlsForm();
  const obj = raw as Record<string, unknown>;
  const insecure = Boolean(obj.insecure_skip_verify);
  const caCert = typeof obj.ca_cert === "string" ? obj.ca_cert : "";
  const clientCert = typeof obj.client_cert === "string" ? obj.client_cert : "";
  const rawKey = typeof obj.client_key === "string" ? obj.client_key : "";
  const hasSavedKey = rawKey.trim() === MASKED_SECRET_VALUE;
  const clientKey = hasSavedKey ? "" : rawKey;
  const enabled = Boolean(
    insecure ||
      caCert.trim() ||
      clientCert.trim() ||
      clientKey.trim() ||
      hasSavedKey,
  );
  return {
    enabled,
    insecure_skip_verify: insecure,
    ca_cert: caCert,
    client_cert: clientCert,
    client_key: clientKey,
    has_saved_key: hasSavedKey,
  };
}

export function tlsFormToSpec(form: TlsFormState): UpstreamTlsSpec | null {
  if (!form.enabled) return null;
  const ca_cert = form.ca_cert.trim() || null;
  const client_cert = form.client_cert.trim() || null;
  const client_key = form.client_key.trim()
    ? form.client_key.trim()
    : form.has_saved_key
      ? MASKED_SECRET_VALUE
      : null;
  const insecure_skip_verify = Boolean(form.insecure_skip_verify);
  if (!insecure_skip_verify && !ca_cert && !client_cert && !client_key) {
    return null;
  }
  return {
    insecure_skip_verify,
    ...(ca_cert ? { ca_cert } : {}),
    ...(client_cert ? { client_cert } : {}),
    ...(client_key ? { client_key } : {}),
  };
}

export function validateTlsFormClient(form: TlsFormState): string[] {
  if (!form.enabled) return [];
  const issues: string[] = [];
  const ca = form.ca_cert.trim();
  if (ca && !ca.startsWith("-----BEGIN ")) {
    issues.push("ca_cert_pem");
  }
  const cert = form.client_cert.trim();
  if (cert && !cert.startsWith("-----BEGIN ")) {
    issues.push("client_cert_pem");
  }
  const key = form.client_key.trim();
  if (key && !key.startsWith("-----BEGIN ")) {
    issues.push("client_key_pem");
  }
  const hasCert = Boolean(cert);
  const hasKey = Boolean(key || form.has_saved_key);
  if (hasCert !== hasKey) {
    issues.push("mtls_pair_incomplete");
  }
  return issues;
}

export type EndpointTagGroup = {
  tag: string;
  items: Array<{ ep: ConnectorEndpoint; index: number }>;
};

export function groupEndpointsByTag(
  endpoints: ConnectorEndpoint[],
  query = "",
): EndpointTagGroup[] {
  const needle = query.trim().toLowerCase();
  const byTag = new Map<string, Array<{ ep: ConnectorEndpoint; index: number }>>();
  endpoints.forEach((ep, index) => {
    if (needle) {
      const hay = [
        ep.method || "",
        ep.name || "",
        ep.path || "",
        ep.channel_code || "",
        ep.tag || "",
      ]
        .join(" ")
        .toLowerCase();
      if (!hay.includes(needle)) return;
    }
    const tag = (ep.tag || "").trim();
    const bucket = byTag.get(tag);
    if (bucket) bucket.push({ ep, index });
    else byTag.set(tag, [{ ep, index }]);
  });
  return [...byTag.entries()].map(([tag, items]) => ({ tag, items }));
}

export function normalizeWorkbenchEndpoint(
  ep: ConnectorEndpoint,
  index: number,
): ConnectorEndpoint {
  const encoding = resolvedBodyEncoding(ep);
  return ensureEndpointAdapterFields({
    ...ep,
    id: ep.id || `ep-${index + 1}`,
    method: ep.method || "GET",
    path: typeof ep.path === "string" ? ep.path : "/",
    body_encoding: encoding,
    ...(encoding === "multipart" || Array.isArray(ep.multipart_parts)
      ? { multipart_parts: normalizeMultipartPartList(ep.multipart_parts) }
      : {}),
    name: typeof ep.name === "string" ? ep.name : "",
    headers: ep.headers || {},
    query: ep.query || {},
    assertions: Array.isArray(ep.assertions) ? ep.assertions : [],
    captures: normalizeCaptureList(ep.captures),
    gate: ep.gate !== false,
    adapter: ep.adapter || "http_json",
  });
}

export function blankWorkbenchEndpoint(index = 0): ConnectorEndpoint {
  return normalizeWorkbenchEndpoint(
    {
      id: `ep-${Date.now().toString(36)}`,
      name: "",
      method: "GET",
      path: "",
      adapter: "http_json",
      assertions: [],
      gate: true,
    },
    index,
  );
}

export async function fileToBase64(file: File): Promise<string> {
  const buf = await file.arrayBuffer();
  const bytes = new Uint8Array(buf);
  const chunk = 0x8000;
  let binary = "";
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

export function recordFromUnknown(value: unknown): Record<string, string> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return {};
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
    if (k) out[k] = v == null ? "" : String(v);
  }
  return out;
}

export function toConnectorEndpoint(
  parsed: ParsedImportEndpoint,
  index: number,
): ConnectorEndpoint {
  return {
    id: parsed.id || `ep-${index + 1}`,
    name: parsed.name,
    method: parsed.method,
    path: parsed.path,
    headers: parsed.headers || {},
    query: parsed.query || {},
    body: parsed.body,
    ...(parsed.body_encoding ? { body_encoding: parsed.body_encoding } : {}),
    ...(parsed.body_content_type
      ? { body_content_type: parsed.body_content_type }
      : {}),
    ...(parsed.multipart_parts?.length
      ? { multipart_parts: normalizeMultipartPartList(parsed.multipart_parts) }
      : {}),
    assertions: parsed.assertions?.length ? parsed.assertions : defaultAssertions(),
    gate: parsed.gate !== false,
    tag: parsed.tag,
  };
}

export function mergeImportedEndpoints(
  current: ConnectorEndpoint[],
  incoming: ParsedImportEndpoint[],
): ConnectorEndpoint[] {
  const next = [...current];
  incoming.forEach((ep, i) => {
    const mapped = toConnectorEndpoint(ep, next.length + i);
    const clash = next.some((e) => e.id === mapped.id);
    if (clash) mapped.id = `ep-${Date.now().toString(36)}-${next.length + i}`;
    next.push(mapped);
  });
  return next;
}

export type ChannelDraft = {
  endpoint_id?: string;
  channel_code: string;
  name: string;
  path_prefix: string;
  cost_price?: string;
  qps_limit: number;
};

export function autoChannelsFromEndpoints(
  endpoints: ConnectorEndpoint[],
): ChannelDraft[] {
  if (!endpoints.length) {
    return [
      {
        channel_code: "DEFAULT",
        name: "default",
        path_prefix: "/",
        qps_limit: 0,
      },
    ];
  }
  return endpoints.map((ep, i) => {
    const name = ep.name || ep.path || "endpoint";
    const path = ep.path || "/";
    const code = (ep.channel_code || "").trim() || suggestChannelCode(ep, i);
    return {
      endpoint_id: ep.id,
      channel_code: code,
      name,
      path_prefix: (ep.path_prefix || path || "/").trim() || "/",
      ...(ep.cost_price ? { cost_price: ep.cost_price } : {}),
      qps_limit:
        typeof ep.qps_limit === "number" && Number.isFinite(ep.qps_limit)
          ? ep.qps_limit
          : 0,
    };
  });
}

export function suggestChannelCode(
  ep: Pick<ConnectorEndpoint, "name" | "path">,
  index: number,
): string {
  const name = ep.name || ep.path || "endpoint";
  return (
    name
      .replace(/[^A-Za-z0-9]/g, "")
      .toUpperCase()
      .slice(0, 20) || `EP${index + 1}`
  );
}

export type RunView = {
  status?: number;
  url?: string;
  headers?: Record<string, string>;
  body?: string;
};

function asStageList(run: ConnectorRun | null | undefined): StageResult[] {
  const stages = run?.stages;
  return Array.isArray(stages) ? stages : [];
}

export function extractRunResponse(run: ConnectorRun | null | undefined): RunView {
  if (!run) return {};
  const preview = run.response_preview;
  if (preview && (preview.body_preview || preview.status != null || preview.url)) {
    return {
      status: preview.status,
      url: preview.url,
      headers: preview.headers,
      body: preview.body_preview,
    };
  }
  const stages = asStageList(run);
  const prefer = ["response_transform", "upstream"];
  const picked =
    stages.find((s) => prefer.includes(s.name) && s.response_summary) ||
    [...stages].reverse().find((s) => s.response_summary);
  const rs = picked?.response_summary || {};
  const headers = (rs.headers_masked || rs.headers) as Record<string, string> | undefined;
  return {
    status: typeof rs.status === "number" ? rs.status : undefined,
    url: typeof rs.url === "string" ? rs.url : undefined,
    headers,
    body: typeof rs.body_preview === "string" ? rs.body_preview : undefined,
  };
}

export function extractPipeline(run: ConnectorRun | null | undefined) {
  const stages = asStageList(run);
  const byName = (name: string) => stages.find((s) => s.name === name);
  const auth = byName("auth");
  const reqTx = byName("request_transform");
  const upstream = byName("upstream");
  const resTx = byName("response_transform");
  return {
    stages,
    auth,
    transformedRequest: reqTx?.request_summary || upstream?.request_summary,
    upstreamResponse: upstream?.response_summary,
    tenantResponse: resTx?.response_summary || extractRunResponse(run),
  };
}

export type GateEpStatus = {
  id: string;
  name: string;
  method: string;
  path: string;
  gated: boolean;
  ok: boolean;
  lastOkAt?: string;
  reason?: string;
  fingerprint?: string | null;
};

/** Map GET draft.gate[] onto the current endpoint list. SPA does not hash. */
export function gateViewFromServer(
  endpoints: ConnectorEndpoint[],
  server: DraftGateItem[] | undefined,
): { ok: number; total: number; items: GateEpStatus[] } {
  const byKey = new Map<string, DraftGateItem>();
  for (const g of server || []) {
    if (g.endpoint_key) byKey.set(g.endpoint_key, g);
  }
  const items: GateEpStatus[] = endpoints.map((ep, i) => {
    const id = ep.id || `ep-${i + 1}`;
    const aliases = [ep.id, ep.name, ep.path, id].filter(
      (s): s is string => Boolean(s && s.length),
    );
    let hit: DraftGateItem | undefined;
    for (const a of aliases) {
      hit = byKey.get(a);
      if (hit) break;
    }
    const gated = ep.gate !== false && hit?.reason !== "skipped";
    const met = hit?.met === true;
    return {
      id,
      name: ep.name || ep.path || id,
      method: ep.method || "GET",
      path: ep.path || "/",
      gated,
      ok: !gated || met,
      reason: hit?.reason,
      fingerprint: hit?.fingerprint ?? null,
    };
  });
  const gatedItems = items.filter((x) => x.gated);
  return {
    ok: gatedItems.filter((x) => x.ok).length,
    total: gatedItems.length,
    items,
  };
}

const TOKENISH_HEADER =
  /^(authorization|proxy-authorization|x-api-key|api-key|x-auth-token|x-access-token)$/i;

/** Headers that still look like tokens after auth_flow inject_key strip (hint only). */
export function leftoverTokenHeaderNames(args: {
  endpoints: ConnectorEndpoint[];
  authEnabled: boolean;
  injectTo?: string;
  injectKey?: string;
}): string[] {
  if (!args.authEnabled) return [];
  const injectTo = (args.injectTo || "header").trim().toLowerCase();
  const injectKey = (args.injectKey || "Authorization").trim().toLowerCase();
  const found = new Set<string>();
  for (const ep of args.endpoints) {
    const names = ep.header_entries?.length
      ? ep.header_entries
          .filter((r) => r.enabled !== false && r.key.trim())
          .map((r) => r.key)
      : Object.keys(ep.headers || {});
    for (const rawKey of names) {
      const key = rawKey.trim();
      if (!key) continue;
      if (injectTo === "header" && key.toLowerCase() === injectKey) continue;
      if (TOKENISH_HEADER.test(key)) found.add(key);
    }
  }
  return [...found];
}

function escapeSingleQuotes(raw: string): string {
  return raw.replace(/'/g, `'\\''`);
}

export function buildCurl(opts: {
  baseUrl: string;
  method: string;
  path: string;
  headers?: Record<string, string>;
  query?: Record<string, string>;
  body?: unknown;
  bodyEncoding?: BodyEncoding;
  multipartParts?: MultipartPartSpec[];
}): string {
  const u = new URL(
    (opts.path || "/").startsWith("http")
      ? opts.path
      : `${(opts.baseUrl || "http://localhost").replace(/\/$/, "")}${opts.path || "/"}`,
  );
  Object.entries(opts.query || {}).forEach(([k, v]) => u.searchParams.set(k, v));
  const isMultipart =
    opts.bodyEncoding === "multipart" &&
    Array.isArray(opts.multipartParts) &&
    opts.multipartParts.length > 0;
  const parts = [`curl -sS -X ${opts.method || "GET"} '${u.toString()}'`];
  Object.entries(opts.headers || {}).forEach(([k, v]) => {
    if (isMultipart && k.trim().toLowerCase() === "content-type") return;
    parts.push(`  -H '${escapeSingleQuotes(k)}: ${escapeSingleQuotes(v)}'`);
  });
  if (isMultipart && opts.multipartParts) {
    for (const part of opts.multipartParts) {
      if (!part?.name) continue;
      if (part.kind === "file_base64") {
        const dyn = part.filename_field
          ? getByObjectFieldPath(opts.body, part.filename_field)
          : undefined;
        const filename =
          (typeof dyn === "string" && dyn.trim()) ||
          part.default_filename?.trim() ||
          "file.bin";
        const typeSuffix = part.content_type?.trim()
          ? `;type=${part.content_type.trim()}`
          : "";
        parts.push(
          `  -F '${escapeSingleQuotes(`${part.name}=@${filename}${typeSuffix}`)}'`,
        );
      } else {
        const val = getByObjectFieldPath(opts.body, part.source_field);
        const textVal =
          val == null
            ? ""
            : typeof val === "string"
              ? val
              : String(val);
        const flag =
          textVal.startsWith("@") || textVal.startsWith("<")
            ? "--form-string"
            : "-F";
        parts.push(
          `  ${flag} '${escapeSingleQuotes(`${part.name}=${textVal}`)}'`,
        );
      }
    }
    return parts.join(" \\\n");
  }
  if (opts.body != null && opts.body !== "") {
    const raw = typeof opts.body === "string" ? opts.body : JSON.stringify(opts.body);
    parts.push(`  -d '${escapeSingleQuotes(raw)}'`);
  }
  return parts.join(" \\\n");
}

export function lastAuthJson(run: ConnectorRun | null | undefined): string {
  const stages = asStageList(run);
  const auth = stages.find((s) => s.name === "auth");
  const body = auth?.response_summary?.body_preview;
  return typeof body === "string" ? body : "";
}
